//! Вкладка «Лобби»: кто с вами в группе, в выборе чемпионов и в игре.
//!
//! Откуда имена:
//! - **группа** — `/lol-lobby/v2/lobby` клиента League (имена там и так видны);
//! - **выбор чемпионов** — участники комнаты чата выбора чемпионов из Riot Client
//!   (`/chat/v5/participants`, комнаты с «champ-select» в `cid`) плюс сессия выбора
//!   (`/lol-champ-select/v1/session`): из неё позиции и чемпионы. В ранговых клиент
//!   скрывает имена союзников в сессии, а в чате они есть — так работает и reveal;
//! - **игра** (с экрана загрузки) — `/lol-gameflow/v1/session`: обе команды, линии и
//!   чемпионы.
//!
//! Здесь только типы и чистые функции. Опрос клиента — в backend.rs, а что уже загружено и
//! что пора обновить, помнит lobby_cache.rs.

use std::collections::{HashMap, HashSet};

use crate::clash::position_order;
use crate::error::AppError;
use crate::history::{self, Queue};
use crate::lcu::models::{ChatParticipant, LcuChampSelectSession, LcuGameData, LcuGameMember, LcuGameflowSession};
use crate::profile::{self, ChampionSort};
use crate::riot::models::is_arena;
use crate::riot::{MatchSummary, RankedQueues, RankedStats, Region, RiotId};
use crate::storage::AccountId;

/// Этап, на котором сейчас игрок.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LobbyPhase {
    /// Клиент League не запущен.
    #[default]
    NoClient,
    /// Клиент запущен, но вы не в лобби.
    Idle,
    /// В группе (лобби) до поиска игры.
    Party,
    /// Поиск игры или окно «Принять».
    Queue,
    ChampSelect,
    /// Загрузка, игра, экран после игры.
    InGame,
}

impl LobbyPhase {
    /// Из ответа `/lol-gameflow/v1/gameflow-phase`.
    /// Игра ещё идёт (до экрана после игры). На «EndOfGame» клиент уже знает новые LP.
    pub fn game_running(phase: &str) -> bool {
        matches!(
            phase,
            "GameStart" | "InProgress" | "Reconnect" | "WaitingForStats" | "PreEndOfGame"
        )
    }

    pub fn from_gameflow(phase: &str) -> Self {
        match phase {
            "Lobby" => Self::Party,
            "Matchmaking" | "ReadyCheck" | "CheckedIntoTournament" => Self::Queue,
            "ChampSelect" => Self::ChampSelect,
            "GameStart" | "InProgress" | "Reconnect" | "WaitingForStats" | "PreEndOfGame"
            | "EndOfGame" => Self::InGame,
            _ => Self::Idle, // "None" и всё незнакомое
        }
    }

    /// Есть что показать (вкладка «Лобби» помечается точкой).
    pub fn is_active(self) -> bool {
        matches!(self, Self::Party | Self::Queue | Self::ChampSelect | Self::InGame)
    }
}

/// Позиция в выборе чемпионов.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    Top,
    Jungle,
    Middle,
    Bottom,
    Utility,
}

impl Position {
    pub fn from_lcu(s: &str) -> Option<Self> {
        Some(match s {
            "top" => Self::Top,
            "jungle" => Self::Jungle,
            "middle" => Self::Middle,
            "bottom" => Self::Bottom,
            "utility" => Self::Utility,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Top => "Топ",
            Self::Jungle => "Лес",
            Self::Middle => "Мид",
            Self::Bottom => "Бот",
            Self::Utility => "Поддержка",
        }
    }
}

/// Уровень, иконка и ранги игрока (из клиента League).
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerProfile {
    pub profile_icon_id: i32,
    pub summoner_level: i64,
    pub ranked: RankedQueues,
}

/// Данные об игроке, которые загружаются отдельно от состава лобби.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Loaded<T> {
    /// Ещё загружаются.
    #[default]
    Waiting,
    Ready(T),
    /// Несколько попыток подряд не удались: вместо «загружаю…» показываем «нет данных».
    Failed,
}

impl<T> Loaded<T> {
    /// Значение, если оно уже есть.
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            Self::Waiting | Self::Failed => None,
        }
    }

    pub fn is_waiting(&self) -> bool {
        matches!(self, Self::Waiting)
    }

    /// То же состояние с другим значением (как `Option::map`).
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Loaded<U> {
        match self {
            Self::Waiting => Loaded::Waiting,
            Self::Ready(value) => Loaded::Ready(f(value)),
            Self::Failed => Loaded::Failed,
        }
    }
}

/// Игрок вкладки «Лобби»: участник группы, союзник или противник.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LobbyPlayer {
    /// Пусто — скрытый игрок, имя узнать не удалось.
    pub puuid: String,
    pub riot_id: Option<RiotId>,
    pub is_self: bool,
    /// Клиент скрывает его в выборе чемпионов (соло/дуо): ник известен только из чата.
    /// Про такого показываем ник и ранг; форма, линия и пати — уже с экрана загрузки,
    /// когда игроков видят все.
    pub hidden: bool,
    /// Место в выборе чемпионов (порядок пиков).
    pub cell_id: Option<i64>,
    pub position: Option<Position>,
    /// 0 — ещё не выбран или неизвестен.
    pub champion_id: i32,
    /// Название чемпиона на языке клиента.
    pub champion: Option<String>,
    pub profile: Loaded<PlayerProfile>,
    /// Что видно по последним играм.
    pub history: Loaded<PlayHistory>,
    /// Похоже, играет вместе с кем-то из своей команды (см. [`mark_premades`]).
    pub premade: Option<Premade>,
    /// Прошлые игры с этим игроком (по архиву всех ваших аккаунтов); `None` — не встречались.
    pub met: Option<Encounters>,
}

impl LobbyPlayer {
    pub fn new(puuid: String) -> Self {
        Self {
            puuid,
            ..Self::default()
        }
    }
}

/// Игра, которая идёт прямо сейчас («в игре · экко · 12 мин»).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveGame {
    /// Номер игры (как в «RU_573082534» после подчёркивания).
    pub game_id: i64,
    pub queue_id: i32,
    pub champion_id: i32,
    /// Название чемпиона; пустое — неизвестно.
    pub champion: String,
    /// «top» … «utility»; пусто — неизвестна или в режиме нет позиций.
    pub position: String,
    /// Когда началась (unix-время). Для игры из клиента — когда мы её впервые увидели.
    pub started_at: i64,
}

impl LiveGame {
    /// Игра аккаунта `my_puuid` из ответа клиента League.
    pub fn from_session(
        session: &LcuGameflowSession,
        my_puuid: &str,
        champions: &HashMap<i32, String>,
        now: i64,
    ) -> Option<Self> {
        let data = &session.game_data;
        if data.game_id <= 0 {
            return None;
        }
        let champion_id = data
            .player_champion_selections
            .iter()
            .find(|s| s.puuid == my_puuid)
            .map_or(0, |s| s.champion_id);
        let position = data
            .team_one
            .iter()
            .chain(&data.team_two)
            .find(|m| m.puuid == my_puuid)
            .map(|m| m.selected_position.to_lowercase())
            // «none» и всё незнакомое — позиции нет.
            .filter(|p| Position::from_lcu(p).is_some())
            .unwrap_or_default();
        Some(Self {
            game_id: data.game_id,
            queue_id: data.queue.id,
            champion_id,
            champion: champions.get(&champion_id).cloned().unwrap_or_default(),
            position,
            started_at: now,
        })
    }

    /// «в игре · экко · 12 мин».
    pub fn label(&self, now: i64) -> String {
        let mut text = "в игре".to_string();
        if !self.champion.is_empty() {
            text.push_str(&format!(" · {}", self.champion.to_lowercase()));
        }
        text.push_str(&format!(" · {} мин", (now - self.started_at).max(0) / 60));
        text
    }
}

/// Что показывает вкладка «Лобби».
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LobbyState {
    pub phase: LobbyPhase,
    /// Номер очереди: 420 — соло/дуо, 440 — флекс, 0 — неизвестна.
    pub queue_id: i32,
    /// Группа или своя команда.
    pub players: Vec<LobbyPlayer>,
    /// Почему имён может не хватать (чат ещё не подключился и т.п.).
    pub problem: Option<AppError>,
    /// Игра, которая сейчас идёт у аккаунта из клиента.
    pub game: Option<LiveGame>,
    /// Команда противника — с загрузки игры и до её конца.
    pub enemies: Vec<LobbyPlayer>,
}

impl LobbyState {
    /// Ранг какой очереди показывать: той, в которую играют, а в нерейтинговых — соло/дуо.
    pub fn rank_queue(&self) -> Queue {
        Queue::from_queue_id(self.queue_id).unwrap_or(Queue::Solo)
    }
}

// ----- Кто играет вместе ----------------------------------------------------------

/// Сколько общих игр за одну команду среди последних нужно, чтобы считать игроков пати.
/// Одна общая игра бывает и у незнакомых (попали вместе случайно), две — уже вряд ли.
pub const PREMADE_MIN_GAMES: u32 = 2;

/// Игрок, похоже, в пати с кем-то из своей команды.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Premade {
    /// Номер пати в команде: 0, 1… — по нему цвет подсветки.
    pub group: usize,
    /// С кем: «ник на Чемпионе» и сколько общих игр за одну команду.
    pub mates: Vec<(String, u32)>,
}

/// Ищет пати в команде: двое, у кого в последних играх есть одни и те же игры и в них
/// одинаковый исход (значит, были в одной команде). Связанные цепочкой — одна пати.
pub fn mark_premades(players: &mut [LobbyPlayer]) {
    let n = players.len();
    let mut pairs: Vec<(usize, usize, u32)> = Vec::new();
    for (i, player) in players.iter().enumerate() {
        let Some(mine) = player.history.ready() else { continue };
        for (j, other) in players.iter().enumerate().skip(i + 1) {
            let Some(theirs) = other.history.ready() else { continue };
            let shared = mine.games.iter().filter(|game| theirs.games.contains(game)).count() as u32;
            if shared >= PREMADE_MIN_GAMES {
                pairs.push((i, j, shared));
            }
        }
    }
    // Пати — связные группы: у каждого игрока номер «главного» в его группе.
    let mut leader: Vec<usize> = (0..n).collect();
    for &(i, j, _) in &pairs {
        let (a, b) = (leader[i], leader[j]);
        for l in &mut leader {
            if *l == b {
                *l = a;
            }
        }
    }
    let name = |p: &LobbyPlayer| {
        let who = p.riot_id.as_ref().map_or("игрок", |id| id.game_name.as_str());
        match &p.champion {
            Some(champion) => format!("{who} на {champion}"),
            None => who.to_string(),
        }
    };
    let mut groups: Vec<usize> = Vec::new();
    let marks: Vec<Option<Premade>> = (0..n)
        .map(|i| {
            let mates: Vec<(String, u32)> = pairs
                .iter()
                .filter_map(|&(a, b, shared)| match i {
                    _ if i == a => Some((name(&players[b]), shared)),
                    _ if i == b => Some((name(&players[a]), shared)),
                    _ => None,
                })
                .collect();
            if mates.is_empty() {
                return None;
            }
            let group = groups.iter().position(|&l| l == leader[i]).unwrap_or_else(|| {
                groups.push(leader[i]);
                groups.len() - 1
            });
            Some(Premade { group, mates })
        })
        .collect();
    for (player, mark) in players.iter_mut().zip(marks) {
        player.premade = mark;
    }
}

// ----- «Уже встречались» и «похоже на смурфа» ------------------------------------

/// Одна прошлая игра с этим игроком — строка из архива игр (см. `Db::meetings`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meeting {
    pub match_id: String,
    pub played_at: i64,
    /// Ваш аккаунт, на котором была игра: его номер в базе и «Имя#TAG».
    pub account_id: AccountId,
    pub account: String,
    /// Он был в вашей команде.
    pub same_team: bool,
    /// Вы выиграли.
    pub won: bool,
    /// Чемпион, на котором играл он.
    pub champion: String,
    /// Эта игра глазами вашего аккаунта — чтобы открыть «Подробности игры».
    /// `None` — запись в архиве повреждена.
    pub summary: Option<MatchSummary>,
}

/// Сколько последних общих игр показывать в подсказке и меню строки лобби.
pub const MET_GAMES_SHOWN: usize = 10;

/// Одна общая игра — строка подсказки и пункт меню «уже встречались».
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetGame {
    pub account_id: AccountId,
    /// Ваш аккаунт («Имя#TAG»).
    pub account: String,
    pub same_team: bool,
    pub won: bool,
    /// Чемпион, на котором играл он.
    pub champion: String,
    /// Игра глазами вашего аккаунта.
    pub summary: MatchSummary,
}

/// «сегодня», «вчера», «5 дн. назад».
pub fn days_ago(at: i64, now: i64) -> String {
    match (now - at).max(0) / 86_400 {
        0 => "сегодня".to_string(),
        1 => "вчера".to_string(),
        n => format!("{n} дн. назад"),
    }
}

/// Сколько раз вы уже играли с этим игроком или против него. Ремейки не считаются.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Encounters {
    /// Игры, где он был в вашей команде, и ваши победы в них.
    pub with: u32,
    pub with_wins: u32,
    /// Игры против него и ваши победы в них.
    pub against: u32,
    pub against_wins: u32,
    /// Последняя встреча: когда (unix-время), на каком вашем аккаунте, на ком играл он.
    pub last_at: i64,
    pub last_account: String,
    pub last_champion: String,
    /// Последние общие игры (не больше [`MET_GAMES_SHOWN`]), новые первыми.
    pub recent: Vec<MetGame>,
}

impl Encounters {
    /// Собирает встречи из строк архива. Одна и та же игра может быть в архиве двух
    /// ваших аккаунтов (играли вместе) — считаем её один раз. `None` — встреч нет.
    pub fn from_meetings(meetings: &[Meeting]) -> Option<Self> {
        let mut seen = HashSet::new();
        let mut result = Self::default();
        for m in meetings {
            if !seen.insert(m.match_id.as_str()) {
                continue;
            }
            if m.same_team {
                result.with += 1;
                result.with_wins += u32::from(m.won);
            } else {
                result.against += 1;
                result.against_wins += u32::from(m.won);
            }
            if m.played_at >= result.last_at {
                result.last_at = m.played_at;
                result.last_account = m.account.clone();
                result.last_champion = m.champion.clone();
            }
            if let Some(summary) = &m.summary {
                result.recent.push(MetGame {
                    account_id: m.account_id,
                    account: m.account.clone(),
                    same_team: m.same_team,
                    won: m.won,
                    champion: m.champion.clone(),
                    summary: summary.clone(),
                });
            }
        }
        result.recent.sort_by_key(|g| std::cmp::Reverse(g.summary.played_at));
        result.recent.truncate(MET_GAMES_SHOWN);
        (result.games() > 0).then_some(result)
    }

    pub fn games(&self) -> u32 {
        self.with + self.against
    }

    /// Метка в таблице: «↺3».
    pub fn mark(&self) -> String {
        format!("↺{}", self.games())
    }

    /// Подсказка: «Уже встречались: 3 игры, вместе — 2 (побед 1), против — 1 (побед 0).
    /// Последняя — 5 дн. назад, на аккаунте X; он играл на Ари.»
    pub fn describe(&self, now: i64) -> String {
        let mut parts = Vec::new();
        if self.with > 0 {
            parts.push(format!("в вашей команде — {} (ваших побед {})", self.with, self.with_wins));
        }
        if self.against > 0 {
            parts.push(format!("против вас — {} (ваших побед {})", self.against, self.against_wins));
        }
        let when = days_ago(self.last_at, now);
        let mut text = format!("Уже встречались: {}, {}.", games_count(self.games()), parts.join(", "));
        text.push_str(&format!("\nПоследняя игра — {when}, ваш аккаунт {}", self.last_account));
        if !self.last_champion.is_empty() {
            text.push_str(&format!("; он играл на чемпионе «{}»", self.last_champion));
        }
        text.push('.');
        text
    }
}

/// «1 игра», «3 игры», «5 игр».
pub fn games_count(n: u32) -> String {
    let word = match (n % 10, n % 100) {
        (1, 11) => "игр",
        (1, _) => "игра",
        (2..=4, 12..=14) => "игр",
        (2..=4, _) => "игры",
        _ => "игр",
    };
    format!("{n} {word}")
}

/// Ниже этого уровня аккаунт считаем новым (для пометки «смурф?»).
pub const SMURF_LEVEL: i64 = 60;

/// Сколько игр в solo/duo нужно, чтобы винрейту можно было верить.
pub const SMURF_MIN_GAMES: u32 = 15;
/// Винрейт в solo/duo (в процентах), начиная с которого новый аккаунт похож на смурфа.
pub const SMURF_WINRATE: f32 = 60.0;

/// Похоже ли на смурфа: аккаунт новый (уровень ниже [`SMURF_LEVEL`]) и много побеждает
/// в solo/duo (от [`SMURF_WINRATE`]% хотя бы за [`SMURF_MIN_GAMES`] игр). Возвращает
/// пояснение для подсказки; `None` — не похоже или поражения неизвестны (клиент скрывает
/// их у чужих аккаунтов, а Riot API-ключа нет). Это только догадка по цифрам.
pub fn smurf_hint(profile: Option<&PlayerProfile>) -> Option<String> {
    let profile = profile?;
    let level = profile.summoner_level;
    if level <= 0 || level >= SMURF_LEVEL {
        return None;
    }
    let solo = profile.ranked.solo.as_ref()?;
    let games = solo.games().filter(|g| *g >= SMURF_MIN_GAMES)?;
    let winrate = solo.winrate().filter(|wr| *wr >= SMURF_WINRATE)?;
    Some(format!("Похоже на смурфа: уровень {level}, {winrate:.0}% побед в solo/duo за {}.", games_count(games)))
}

/// Форма игрока по последним играм (без ремейков, тренировок и своих игр).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecentForm {
    pub games: u32,
    pub wins: u32,
    pub kills: u32,
    pub deaths: u32,
    pub assists: u32,
    /// Игры и победы на чемпионе, которого он взял сейчас.
    pub champion_games: u32,
    pub champion_wins: u32,
    /// Серия: +3 — три победы подряд, -2 — два поражения (с последней игры).
    pub streak: i32,
}

impl RecentForm {
    /// `matches` — новые первыми (так их отдаёт клиент).
    pub fn from_matches(matches: &[MatchSummary], champion_id: i32) -> Self {
        let mut form = Self::default();
        let mut streak_open = true;
        for game in matches.iter().filter(|m| m.counts()) {
            form.games += 1;
            form.wins += u32::from(game.win);
            form.kills += game.me.kills;
            form.deaths += game.me.deaths;
            form.assists += game.me.assists;
            if champion_id > 0 && game.me.champion_id == champion_id {
                form.champion_games += 1;
                form.champion_wins += u32::from(game.win);
            }
            // Серия идёт, пока результат совпадает с самой последней игрой.
            if streak_open {
                let step = if game.win { 1 } else { -1 };
                if form.streak == 0 || form.streak.signum() == step {
                    form.streak += step;
                } else {
                    streak_open = false;
                }
            }
        }
        form
    }

    /// Процент побед; `None` — игр нет.
    pub fn winrate(&self) -> Option<u32> {
        percent(self.wins, self.games)
    }

    /// То же на чемпионе, которого он взял; `None` — среди последних игр его нет.
    pub fn champion_winrate(&self) -> Option<u32> {
        percent(self.champion_wins, self.champion_games)
    }

    /// KDA: (убийства + помощь) / смерти.
    pub fn kda(&self) -> f32 {
        (self.kills + self.assists) as f32 / self.deaths.max(1) as f32
    }
}

/// Процент побед, округлённый до целого: 7 из 11 — 64%.
fn percent(wins: u32, games: u32) -> Option<u32> {
    (games > 0).then(|| (wins * 200 + games) / (games * 2))
}

// ----- Где и на ком обычно играет -------------------------------------------------

/// Сколько чемпионов показывать в «обычно играет».
const USUAL_CHAMPIONS: usize = 3;
/// Чемпион — «обычный», если на нём хотя бы столько игр из последних.
const USUAL_CHAMPION_GAMES: u32 = 2;
/// По скольким играм с известной линией уже можно судить, какая линия для игрока обычная.
const USUAL_LANE_GAMES: u32 = 4;

/// Где и на ком игрок обычно играет — по тем же последним играм, что и [`RecentForm`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Habits {
    /// Сколько игр на каждой линии, частые первыми. Игры без линий (ARAM) сюда не входят.
    pub lanes: Vec<(Position, u32)>,
    /// Самые частые чемпионы: название и сколько игр.
    pub champions: Vec<(String, u32)>,
}

impl Habits {
    /// `names` — названия чемпионов: в истории из клиента есть только их номера.
    pub fn from_matches(matches: &[MatchSummary], names: &HashMap<i32, String>) -> Self {
        Self {
            lanes: profile::positions(matches)
                .into_iter()
                .filter_map(|(lane, totals)| Some((Position::from_lcu(&lane)?, totals.games)))
                .collect(),
            champions: profile::champions(matches, ChampionSort::Games)
                .into_iter()
                .filter(|c| c.totals.games >= USUAL_CHAMPION_GAMES)
                .filter_map(|c| Some((champion_name(c.champion_id, names)?, c.totals.games)))
                .take(USUAL_CHAMPIONS)
                .collect(),
        }
    }

    /// Сколько последних игр с известной линией.
    pub fn lane_games(&self) -> u32 {
        self.lanes.iter().map(|(_, games)| games).sum()
    }

    /// Сколько последних игр на линии `lane`.
    pub fn games_on(&self, lane: Position) -> u32 {
        self.lanes.iter().find(|(l, _)| *l == lane).map_or(0, |(_, games)| *games)
    }

    /// Обычная линия — самая частая. `None` — игр слишком мало, чтобы судить.
    pub fn lane(&self) -> Option<Position> {
        let (lane, _) = self.lanes.first()?;
        (self.lane_games() >= USUAL_LANE_GAMES).then_some(*lane)
    }

    /// Сейчас он не на своей линии: на ней меньше пятой части его последних игр.
    pub fn off_lane(&self, now: Option<Position>) -> bool {
        now.is_some_and(|now| self.lane().is_some() && self.games_on(now) * 5 < self.lane_games())
    }
}

/// Что видно по последним играм игрока.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PlayHistory {
    pub form: RecentForm,
    pub habits: Habits,
    /// Игры без ремейков и Арены: (номер игры, победа) — чтобы найти, кто играет вместе.
    pub games: Vec<(String, bool)>,
}

impl PlayHistory {
    /// `matches` — новые первыми, `champion_id` — кого он взял сейчас (0 — ещё никого).
    pub fn from_matches(matches: &[MatchSummary], champion_id: i32, names: &HashMap<i32, String>) -> Self {
        Self {
            form: RecentForm::from_matches(matches, champion_id),
            habits: Habits::from_matches(matches, names),
            // В Арене побеждает сразу половина игроков: одинаковый исход — ещё не одна команда.
            games: matches
                .iter()
                .filter(|m| !m.remake && !is_arena(m.queue_id))
                .map(|m| (m.id.clone(), m.win))
                .collect(),
        }
    }
}

// ----- Команда целиком --------------------------------------------------------------

/// Какой ранг показывать: очереди, в которую играют, а если его там нет — другой.
pub fn shown_rank(ranked: &RankedQueues, queue: Queue) -> Option<(Queue, &RankedStats)> {
    [queue, queue.other()].into_iter().find_map(|q| Some((q, q.stats(ranked)?)))
}

/// Среднее считаем хотя бы по стольким игрокам: по одному-двум оно ничего не говорит.
const AVERAGE_MIN_PLAYERS: usize = 3;

/// Средние показатели команды — строка над таблицей.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TeamSummary {
    /// Средний ранг на «лестнице» (см. [`history::ladder`]).
    pub rank: Option<i32>,
    /// Средний процент побед в последних играх.
    pub winrate: Option<i32>,
}

impl TeamSummary {
    /// Каждое число появляется, когда загрузились все (или стало ясно, что данных не
    /// будет): иначе среднее прыгало бы с каждым игроком. Пока союзники скрыты, не считаем.
    pub fn of(team: &[LobbyPlayer], queue: Queue) -> Self {
        if team.iter().any(|p| p.hidden) {
            return Self::default();
        }
        let ranks = team
            .iter()
            .filter_map(|p| shown_rank(&p.profile.ready()?.ranked, queue))
            .map(|(_, stats)| history::ladder(stats));
        let winrates = team.iter().filter_map(|p| p.history.ready()?.form.winrate()).map(|wr| wr as i32);
        Self {
            rank: if team.iter().any(|p| p.profile.is_waiting()) { None } else { average(ranks) },
            winrate: if team.iter().any(|p| p.history.is_waiting()) { None } else { average(winrates) },
        }
    }
}

fn average(values: impl Iterator<Item = i32>) -> Option<i32> {
    let values: Vec<i32> = values.collect();
    (values.len() >= AVERAGE_MIN_PLAYERS)
        .then(|| (values.iter().sum::<i32>() as f32 / values.len() as f32).round() as i32)
}

// ----- Обе команды (с экрана загрузки) ----------------------------------------------
// Источник — `/lol-gameflow/v1/session`: там PUUID и чемпионы всех десяти игроков.
// Проверено на живой ранговой (RU, 2026-11-21): в `teamOne`/`teamTwo` клиент пропускает
// по одному игроку (видимо, со скрытым профилем), а в `playerChampionSelections` есть все
// десять — первые пять из `teamOne`, следующие пять из `teamTwo`.

/// Обе команды из сессии игры: (своя, противники). `my_puuid` — аккаунт из клиента.
/// `None` — не понять, на какой мы стороне.
pub fn game_teams(data: &LcuGameData, my_puuid: &str) -> Option<(Vec<LobbyPlayer>, Vec<LobbyPlayer>)> {
    let selections = &data.player_champion_selections;
    let is_in = |members: &[LcuGameMember], puuid: &str| members.iter().any(|m| m.puuid == puuid);
    // Сторона по порядку выбора: первые пять — teamOne (нужно, когда игрока нет в списках команд).
    let first_half = |puuid: &str| {
        (selections.len() == 10)
            .then(|| selections.iter().position(|s| s.puuid == puuid).map(|i| i < 5))
            .flatten()
    };
    let i_am_first = if is_in(&data.team_one, my_puuid) {
        true
    } else if is_in(&data.team_two, my_puuid) {
        false
    } else {
        first_half(my_puuid)?
    };
    let team = |members: &[LcuGameMember], first: bool| {
        let listed = members
            .iter()
            .filter(|m| !m.puuid.is_empty())
            .map(|m| (m.puuid.as_str(), Position::from_lcu(&m.selected_position.to_lowercase())));
        // Те, кого нет в списках команд, — по порядку выбора.
        let unlisted = selections
            .iter()
            .map(|s| s.puuid.as_str())
            .filter(|puuid| !puuid.is_empty() && !is_in(&data.team_one, puuid) && !is_in(&data.team_two, puuid))
            .filter(|puuid| first_half(puuid) == Some(first))
            .map(|puuid| (puuid, None));
        let mut team: Vec<LobbyPlayer> = listed
            .chain(unlisted)
            .map(|(puuid, position)| LobbyPlayer {
                is_self: puuid == my_puuid,
                position,
                champion_id: selections.iter().find(|s| s.puuid == puuid).map_or(0, |s| s.champion_id),
                ..LobbyPlayer::new(puuid.to_string())
            })
            .collect();
        fill_last_position(&mut team);
        team.sort_by_key(|p| position_order(p.position));
        team
    };
    let one = team(&data.team_one, true);
    let two = team(&data.team_two, false);
    Some(if i_am_first { (one, two) } else { (two, one) })
}

/// Одному игроку без позиции достаётся единственная оставшаяся. В ARAM позиций нет вовсе —
/// там свободны все пять, и ничего не меняется.
fn fill_last_position(team: &mut [LobbyPlayer]) {
    const ALL: [Position; 5] = [Position::Top, Position::Jungle, Position::Middle, Position::Bottom, Position::Utility];
    let free: Vec<Position> = ALL
        .into_iter()
        .filter(|p| !team.iter().any(|player| player.position == Some(*p)))
        .collect();
    let mut unknown = team.iter_mut().filter(|p| p.position.is_none());
    if let (Some(player), None, [only]) = (unknown.next(), unknown.next(), free.as_slice()) {
        player.position = Some(*only);
    }
}

/// Riot ID из имени и тега, если оба есть.
pub fn riot_id(game_name: &str, tag: &str) -> Option<RiotId> {
    (!game_name.is_empty() && !tag.is_empty()).then(|| RiotId {
        game_name: game_name.to_string(),
        tag_line: tag.to_string(),
    })
}

/// Своя команда в выборе чемпионов.
///
/// 1. Участники комнаты чата выбора чемпионов — это и есть имена союзников.
/// 2. Видимые игроки сессии (в обычных играх клиент показывает всех).
/// 3. Позиции, чемпионы и порядок — из сессии, сопоставляем по PUUID. Кого в ней нет —
///    того клиент скрывает.
/// 4. Скрытые места, для которых имени не нашлось, — заглушки «скрытый игрок».
pub fn champ_select_players(
    chat: &[ChatParticipant],
    session: Option<&LcuChampSelectSession>,
    my_puuid: Option<&str>,
) -> Vec<LobbyPlayer> {
    let members = session.map(|s| s.my_team.as_slice()).unwrap_or_default();
    let local_cell = session.map(|s| s.local_player_cell_id);
    // Выбранный чемпион, а если ещё не выбран — тот, кого игрок навёл.
    let champion_of = |id: i32, intent: i32| if id > 0 { id } else { intent };

    // HashSet::insert возвращает false, если такой PUUID уже был — так убираем повторы.
    let mut seen = HashSet::new();
    let mut players = Vec::new();
    let from_chat = chat
        .iter()
        .filter(|p| p.cid.contains("champ-select") && !p.puuid.is_empty())
        .map(|p| (p.puuid.as_str(), riot_id(&p.game_name, &p.game_tag)));
    let from_session = members
        .iter()
        .filter(|m| !m.puuid.is_empty())
        .map(|m| (m.puuid.as_str(), riot_id(&m.game_name, &m.tag_line)));
    for (puuid, id) in from_chat.chain(from_session) {
        if seen.insert(puuid.to_string()) {
            players.push(LobbyPlayer {
                riot_id: id,
                ..LobbyPlayer::new(puuid.to_string())
            });
        }
    }

    for player in &mut players {
        player.is_self = my_puuid == Some(player.puuid.as_str());
        if let Some(member) = members.iter().find(|m| m.puuid == player.puuid) {
            player.cell_id = Some(member.cell_id);
            player.position = Position::from_lcu(&member.assigned_position);
            player.champion_id = champion_of(member.champion_id, member.champion_pick_intent);
            player.is_self |= Some(member.cell_id) == local_cell;
        }
        player.hidden = player.cell_id.is_none() && !player.is_self;
    }

    // Скрытые места сессии: имя есть у кого-то из «неопознанных» игроков чата,
    // но к месту его не привязать. Заглушки добавляем, только если имён не хватает.
    let unmatched = players.iter().filter(|p| p.cell_id.is_none()).count();
    let hidden: Vec<_> = members.iter().filter(|m| m.puuid.is_empty()).collect();
    for member in hidden.iter().skip(unmatched) {
        players.push(LobbyPlayer {
            hidden: true,
            cell_id: Some(member.cell_id),
            position: Position::from_lcu(&member.assigned_position),
            champion_id: champion_of(member.champion_id, member.champion_pick_intent),
            ..LobbyPlayer::default()
        });
    }

    // По линиям, без линий — по порядку пиков; неопознанные — в конце, по имени.
    players.sort_by_cached_key(|p| {
        (
            position_order(p.position),
            p.cell_id.unwrap_or(i64::MAX),
            p.riot_id.as_ref().map(|id| id.to_string().to_lowercase()),
        )
    });
    players
}

/// Название чемпиона по номеру; `None` — чемпиона ещё нет.
pub fn champion_name(id: i32, names: &HashMap<i32, String>) -> Option<String> {
    (id > 0).then(|| names.get(&id).cloned().unwrap_or_else(|| format!("чемпион #{id}")))
}

// ----- Ссылки на OP.GG (кнопки на вкладке «Лобби», как в reveal) -------------
// Ссылка открывается в браузере только по нажатию; сами по себе имена никуда не уходят.

/// Мультипоиск OP.GG: все игроки на одной странице.
pub fn opgg_multisearch_url(region: Region, ids: &[RiotId]) -> String {
    let names: Vec<String> = ids.iter().map(ToString::to_string).collect();
    format!(
        "https://www.op.gg/multisearch/{}?summoners={}",
        opgg_region(region),
        percent_encode(&names.join(","))
    )
}

/// Профиль одного игрока: `https://www.op.gg/summoners/euw/Имя-TAG`.
pub fn opgg_profile_url(region: Region, id: &RiotId) -> String {
    format!(
        "https://www.op.gg/summoners/{}/{}-{}",
        opgg_region(region),
        percent_encode(&id.game_name),
        percent_encode(&id.tag_line)
    )
}

fn opgg_region(region: Region) -> &'static str {
    match region {
        Region::Br => "br",
        Region::Eune => "eune",
        Region::Euw => "euw",
        Region::Jp => "jp",
        Region::Kr => "kr",
        Region::Lan => "lan",
        Region::Las => "las",
        Region::Me => "me",
        Region::Na => "na",
        Region::Oce => "oce",
        Region::Ru => "ru",
        Region::Sg => "sg",
        Region::Tr => "tr",
        Region::Tw => "tw",
        Region::Vn => "vn",
    }
}

/// Кодирование для адреса: латиница, цифры и `-_.~` как есть, остальное (пробел,
/// `#`, запятая, кириллица) — байты UTF-8 в виде `%XX`.
fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lcu::models::LcuChampSelectMember;

    #[test]
    fn opgg_links_are_encoded() {
        let ids = [
            RiotId::parse("Шрек#RU1").unwrap(),
            RiotId::parse("Big Boss#EUW").unwrap(),
        ];
        assert_eq!(
            opgg_multisearch_url(Region::Ru, &ids),
            "https://www.op.gg/multisearch/ru?summoners=%D0%A8%D1%80%D0%B5%D0%BA%23RU1%2CBig%20Boss%23EUW"
        );
        assert_eq!(
            opgg_profile_url(Region::Euw, &ids[1]),
            "https://www.op.gg/summoners/euw/Big%20Boss-EUW"
        );
    }

    fn chat(cid: &str, name: &str, puuid: &str) -> ChatParticipant {
        ChatParticipant {
            cid: cid.into(),
            game_name: name.into(),
            game_tag: "RU1".into(),
            puuid: puuid.into(),
        }
    }

    fn member(cell: i64, position: &str, puuid: &str, champion: i32) -> LcuChampSelectMember {
        LcuChampSelectMember {
            cell_id: cell,
            assigned_position: position.into(),
            champion_id: champion,
            puuid: puuid.into(),
            ..Default::default()
        }
    }

    #[test]
    fn ranked_champ_select_reveals_names_from_chat() {
        // Ранговая: в сессии виден только свой PUUID, остальные скрыты.
        let session = LcuChampSelectSession {
            local_player_cell_id: 1,
            my_team: vec![
                member(0, "top", "", 0),
                member(1, "jungle", "me", 64),
                member(2, "middle", "", 0),
            ],
            ..Default::default()
        };
        let chat = vec![
            chat("abc@champ-select.ru1.pvp.net", "Союзник", "p2"),
            chat("abc@champ-select.ru1.pvp.net", "Я", "me"),
            chat("xyz@champ-select.ru1.pvp.net", "Другой", "p3"),
            chat("party@sec.ru1.pvp.net", "Друг из чата", "p9"), // не выбор чемпионов
        ];
        let players = champ_select_players(&chat, Some(&session), Some("me"));

        let names: Vec<_> = players
            .iter()
            .map(|p| p.riot_id.as_ref().map(|id| id.game_name.clone()))
            .collect();
        // Сначала свой (место 1), потом неопознанные по имени; заглушек нет — имён хватает.
        assert_eq!(
            names,
            [Some("Я".into()), Some("Другой".into()), Some("Союзник".into())]
        );
        assert!(players[0].is_self);
        assert_eq!(players[0].position, Some(Position::Jungle));
        assert_eq!(players[0].champion_id, 64);
        assert!(players.iter().all(|p| p.puuid != "p9"), "чужие чаты не попадают");
        // Кого клиент скрыл — помечены: про них показываем только ник и ранг.
        let hidden: Vec<bool> = players.iter().map(|p| p.hidden).collect();
        assert_eq!(hidden, [false, true, true]);
    }

    #[test]
    fn hidden_slots_without_names_become_placeholders() {
        let session = LcuChampSelectSession {
            local_player_cell_id: 0,
            my_team: vec![member(0, "bottom", "me", 0), member(1, "utility", "", 0)],
            ..Default::default()
        };
        // Чат не ответил — имён нет.
        let players = champ_select_players(&[], Some(&session), Some("me"));
        assert_eq!(players.len(), 2);
        assert!(players[0].is_self);
        assert_eq!(players[1].riot_id, None);
        assert_eq!(players[1].position, Some(Position::Utility));
        assert!(players[1].hidden && !players[0].hidden);
    }

    /// Во флексе и обычных играх клиент показывает всех: скрытых нет, строки — по линиям.
    #[test]
    fn open_champ_select_is_sorted_by_lane() {
        let mut picking = member(0, "utility", "p1", 0);
        picking.champion_pick_intent = 412; // навёл, но ещё не взял
        let session = LcuChampSelectSession {
            queue_id: Some(440),
            local_player_cell_id: 2,
            my_team: vec![picking, member(1, "top", "p2", 86), member(2, "middle", "me", 103)],
        };
        let players = champ_select_players(&[], Some(&session), Some("me"));
        let list: Vec<_> = players.iter().map(|p| (p.puuid.as_str(), p.champion_id, p.hidden)).collect();
        assert_eq!(list, [("p2", 86, false), ("me", 103, false), ("p1", 412, false)]);
        assert!(players[1].is_self);
    }

    fn game_member(puuid: &str, position: &str) -> crate::lcu::models::LcuGameMember {
        crate::lcu::models::LcuGameMember {
            puuid: puuid.into(),
            selected_position: position.into(),
        }
    }

    fn selection(puuid: &str, champion: i32) -> crate::lcu::models::LcuChampionSelection {
        crate::lcu::models::LcuChampionSelection {
            champion_id: champion,
            puuid: puuid.into(),
        }
    }

    #[test]
    fn game_teams_like_live_ranked_game() {
        // Как в живой ранговой: в каждой команде клиент пропустил по игроку,
        // а в выборе чемпионов есть все десять (первые пять — teamOne).
        let data = LcuGameData {
            game_id: 1,
            team_one: vec![
                game_member("me", "BOTTOM"),
                game_member("a1", "TOP"),
                game_member("a2", "JUNGLE"),
                game_member("a3", "MIDDLE"),
            ],
            team_two: vec![
                game_member("e1", "UTILITY"),
                game_member("e2", "MIDDLE"),
                game_member("e3", "TOP"),
                game_member("e4", "JUNGLE"),
            ],
            player_champion_selections: vec![
                selection("a3", 91),
                selection("me", 42),
                selection("a4", 89),
                selection("a2", 131),
                selection("a1", 82),
                selection("e3", 122),
                selection("e2", 55),
                selection("e5", 222),
                selection("e4", 141),
                selection("e1", 235),
            ],
            ..LcuGameData::default()
        };
        let (mine, enemies) = game_teams(&data, "me").unwrap();
        let list = |team: &[LobbyPlayer]| -> Vec<(String, i32, Option<Position>)> {
            team.iter().map(|p| (p.puuid.clone(), p.champion_id, p.position)).collect()
        };
        let row = |puuid: &str, champion, position| (puuid.to_string(), champion, Some(position));
        assert_eq!(
            list(&enemies),
            [
                row("e3", 122, Position::Top),
                row("e4", 141, Position::Jungle),
                row("e2", 55, Position::Middle),
                row("e5", 222, Position::Bottom), // пропущенный — по оставшейся позиции
                row("e1", 235, Position::Utility),
            ]
        );
        // Своя команда — так же: у всех есть линия и чемпион, даже если в выборе
        // чемпионов клиент их скрывал.
        assert_eq!(
            list(&mine),
            [
                row("a1", 82, Position::Top),
                row("a2", 131, Position::Jungle),
                row("a3", 91, Position::Middle),
                row("me", 42, Position::Bottom),
                row("a4", 89, Position::Utility),
            ]
        );
        assert!(mine[3].is_self && mine.iter().filter(|p| p.is_self).count() == 1);
        assert!(mine.iter().chain(&enemies).all(|p| !p.hidden), "в игре скрытых нет");

        // С другой стороны — команды наоборот; своё место можно найти и по порядку выбора.
        assert_eq!(game_teams(&data, "e1").unwrap().0, enemies_as_seen_by("e1", enemies));
        assert!(game_teams(&data, "a4").unwrap().0.iter().any(|p| p.puuid == "a4" && p.is_self));
        assert!(game_teams(&data, "чужой").is_none(), "не понять, где мы");
    }

    /// Та же команда глазами её игрока `me`: отличается только отметка «это вы».
    fn enemies_as_seen_by(me: &str, mut team: Vec<LobbyPlayer>) -> Vec<LobbyPlayer> {
        for player in &mut team {
            player.is_self = player.puuid == me;
        }
        team
    }

    #[test]
    fn aram_without_positions() {
        let data = LcuGameData {
            team_one: vec![game_member("me", "NONE")],
            team_two: vec![game_member("e1", "NONE"), game_member("e2", "NONE")],
            ..LcuGameData::default()
        };
        let (mine, enemies) = game_teams(&data, "me").unwrap();
        assert_eq!((mine.len(), enemies.len()), (1, 2));
        assert!(mine.iter().chain(&enemies).all(|p| p.position.is_none()));
    }

    fn played(champion: i32, win: bool, remake: bool) -> MatchSummary {
        MatchSummary {
            id: String::new(),
            win,
            remake,
            queue_id: 420,
            played_at: 0,
            duration_secs: 0,
            stats_version: 0,
            me: crate::riot::PlayerStats {
                champion_id: champion,
                kills: 5,
                deaths: 2,
                assists: 5,
                ..Default::default()
            },
        }
    }

    #[test]
    fn recent_form_counts_champion_and_streak() {
        let games = [
            played(222, true, false),
            played(222, true, false),
            played(1, false, true), // ремейк не считаем — и серию он не рвёт
            played(1, true, false),
            played(222, false, false),
        ];
        let form = RecentForm::from_matches(&games, 222);
        assert_eq!((form.games, form.wins), (4, 3));
        assert_eq!((form.champion_games, form.champion_wins), (3, 2));
        assert_eq!(form.streak, 3);
        assert_eq!(form.winrate(), Some(75));
        assert!((form.kda() - 5.0).abs() < 0.01);

        let losing = [played(1, false, false), played(1, false, false), played(1, true, false)];
        assert_eq!(RecentForm::from_matches(&losing, 0).streak, -2);
        // Тренировка перед игрой: ни победы, ни поражения, и серию не рвёт.
        let practice = MatchSummary { queue_id: 3140, ..played(1, true, false) };
        let form = RecentForm::from_matches(&[practice, played(1, false, false), played(1, false, false)], 1);
        assert_eq!((form.games, form.wins, form.champion_games, form.streak), (2, 0, 2, -2));
        assert_eq!(RecentForm::from_matches(&[], 0).winrate(), None);
    }

    /// Игра на чемпионе `champion` и линии `lane` (пустая — без линий, как в ARAM).
    fn on_lane(champion: i32, lane: &str) -> MatchSummary {
        let mut game = played(champion, true, false);
        game.me.position = lane.into();
        game
    }

    #[test]
    fn habits_show_usual_lane_and_champions() {
        let names = HashMap::from([(238, "Зед".to_string()), (84, "Акали".to_string())]);
        let mut games = vec![on_lane(238, "middle"); 7];
        games.extend(vec![on_lane(84, "middle"); 5]);
        games.extend(vec![on_lane(157, "top"); 3]);
        games.extend([on_lane(1, "jungle"), on_lane(2, ""), on_lane(2, "")]); // две последние — ARAM
        games.push(played(238, false, true)); // ремейк не считаем
        let habits = Habits::from_matches(&games, &names);
        assert_eq!(habits.lanes, [(Position::Middle, 12), (Position::Top, 3), (Position::Jungle, 1)]);
        // Трое самых частых; названия нет — номер; один раз сыгранный в список не попадает.
        let champions = [("Зед".to_string(), 7), ("Акали".to_string(), 5), ("чемпион #157".to_string(), 3)];
        assert_eq!(habits.champions, champions);
        assert_eq!(habits.lane(), Some(Position::Middle));

        assert!(habits.off_lane(Some(Position::Bottom)), "на боте не играл ни разу");
        assert!(habits.off_lane(Some(Position::Top)), "3 из 16 — меньше пятой части");
        assert!(!habits.off_lane(Some(Position::Middle)));
        assert!(!habits.off_lane(None), "линия неизвестна — судить не о чем");
    }

    /// По двум-трём играм линию не угадываем и «не на своей линии» не утверждаем.
    #[test]
    fn habits_need_enough_games() {
        let few = Habits::from_matches(&vec![on_lane(1, "top"); 3], &HashMap::new());
        assert_eq!((few.lane(), few.lane_games()), (None, 3));
        assert!(!few.off_lane(Some(Position::Middle)));
        let aram = Habits::from_matches(&vec![on_lane(1, ""); 20], &HashMap::new());
        assert_eq!(aram.lane(), None);
        assert_eq!(aram.champions.len(), 1);
        assert_eq!(Habits::from_matches(&[], &HashMap::new()), Habits::default());
    }

    fn ranked(tier: crate::riot::Tier, lp: i32) -> RankedStats {
        RankedStats {
            tier,
            division: crate::riot::Division::Four,
            lp,
            wins: 10,
            losses: None,
        }
    }

    #[test]
    fn team_summary_waits_for_everyone() {
        use crate::riot::Tier;
        let player = |solo: Option<RankedStats>, flex: Option<RankedStats>, wins: u32| LobbyPlayer {
            profile: Loaded::Ready(PlayerProfile {
                profile_icon_id: 1,
                summoner_level: 100,
                ranked: RankedQueues { solo, flex },
            }),
            history: Loaded::Ready(PlayHistory {
                form: RecentForm { games: 20, wins, ..RecentForm::default() },
                ..PlayHistory::default()
            }),
            ..LobbyPlayer::default()
        };
        let mut team = vec![
            player(Some(ranked(Tier::Gold, 0)), None, 10),
            player(Some(ranked(Tier::Platinum, 0)), Some(ranked(Tier::Iron, 0)), 12),
            // В соло/дуо ранга нет — берём флекс.
            player(None, Some(ranked(Tier::Emerald, 0)), 8),
            player(None, None, 14),
        ];
        let summary = TeamSummary::of(&team, Queue::Solo);
        assert_eq!(summary.rank.map(history::division_label).as_deref(), Some("Платина IV"));
        assert_eq!(summary.winrate, Some(55));

        // Кто-то ещё грузится — среднего нет; данных не будет — считаем по остальным.
        team[3].history = Loaded::Waiting;
        assert_eq!(TeamSummary::of(&team, Queue::Solo).winrate, None);
        assert!(TeamSummary::of(&team, Queue::Solo).rank.is_some());
        team[3].history = Loaded::Failed;
        assert_eq!(TeamSummary::of(&team, Queue::Solo).winrate, Some(50));
        // По двоим среднее не считаем, со скрытыми союзниками — тоже.
        assert_eq!(TeamSummary::of(&team[..2], Queue::Solo), TeamSummary::default());
        team[0].hidden = true;
        assert_eq!(TeamSummary::of(&team, Queue::Solo), TeamSummary::default());
    }

    /// Показываем ранг очереди, в которую играют; если его нет — другой, с указанием какой.
    #[test]
    fn rank_of_the_queue_being_played() {
        use crate::riot::Tier;
        let state = |queue_id| LobbyState { queue_id, ..LobbyState::default() };
        assert_eq!(state(440).rank_queue(), Queue::Flex);
        assert_eq!((state(420).rank_queue(), state(450).rank_queue()), (Queue::Solo, Queue::Solo));
        let both = RankedQueues {
            solo: Some(ranked(Tier::Gold, 1)),
            flex: Some(ranked(Tier::Silver, 2)),
        };
        assert_eq!(shown_rank(&both, Queue::Flex).map(|(q, s)| (q, s.lp)), Some((Queue::Flex, 2)));
        let solo_only = RankedQueues { flex: None, ..both };
        assert_eq!(shown_rank(&solo_only, Queue::Flex).map(|(q, s)| (q, s.lp)), Some((Queue::Solo, 1)));
        assert_eq!(shown_rank(&RankedQueues::default(), Queue::Solo), None);
    }

    #[test]
    fn gameflow_phases() {
        assert_eq!(LobbyPhase::from_gameflow("ChampSelect"), LobbyPhase::ChampSelect);
        assert_eq!(LobbyPhase::from_gameflow("Lobby"), LobbyPhase::Party);
        assert_eq!(LobbyPhase::from_gameflow("ReadyCheck"), LobbyPhase::Queue);
        assert_eq!(LobbyPhase::from_gameflow("InProgress"), LobbyPhase::InGame);
        assert_eq!(LobbyPhase::from_gameflow("None"), LobbyPhase::Idle);
        assert!(!LobbyPhase::Idle.is_active());
        assert!(LobbyPhase::game_running("WaitingForStats"));
        assert!(!LobbyPhase::game_running("EndOfGame"), "после игры — уже можно обновлять");
        assert!(!LobbyPhase::game_running("Lobby"));
    }

    fn meeting(id: &str, at: i64, same_team: bool, won: bool) -> Meeting {
        Meeting {
            match_id: id.into(),
            played_at: at,
            account_id: 1,
            account: format!("main#{at}"),
            same_team,
            won,
            champion: format!("чемп {at}"),
            summary: Some(MatchSummary {
                id: id.into(),
                win: won,
                remake: false,
                queue_id: 420,
                played_at: at,
                duration_secs: 1800,
                stats_version: crate::riot::models::MATCH_STATS_VERSION,
                me: Default::default(),
            }),
        }
    }

    /// Пати: две общие игры с одинаковым исходом — вместе; одна общая игра или разный
    /// исход (были в разных командах) — нет. Цепочка A–B, B–C — одна пати.
    #[test]
    fn premades_need_two_shared_games_on_one_side() {
        let player = |name: &str, games: &[(&str, bool)]| LobbyPlayer {
            riot_id: RiotId::parse(&format!("{name}#RU1")).ok(),
            champion: Some(format!("Чемп{name}")),
            history: Loaded::Ready(PlayHistory {
                games: games.iter().map(|(id, win)| (id.to_string(), *win)).collect(),
                ..PlayHistory::default()
            }),
            ..LobbyPlayer::default()
        };
        let mut team = vec![
            player("A", &[("g1", true), ("g2", false), ("g9", true)]),
            player("B", &[("g1", true), ("g2", false), ("g3", true), ("g4", true)]),
            player("C", &[("g3", true), ("g4", true)]),
            player("D", &[("g5", true), ("g6", true), ("g9", true)]),
            player("E", &[("g5", false), ("g6", false), ("g7", true), ("g8", true)]),
        ];
        // F и G — отдельная пати во второй группе.
        team.push(player("F", &[("g7", true), ("g8", true)]));
        team.push(player("G", &[("g7", true), ("g8", true)]));
        mark_premades(&mut team);
        let groups: Vec<Option<usize>> = team.iter().map(|p| p.premade.as_ref().map(|m| m.group)).collect();
        assert_eq!(groups, [Some(0), Some(0), Some(0), None, Some(1), Some(1), Some(1)]);
        let b = team[1].premade.as_ref().unwrap();
        assert_eq!(b.mates, [("A на ЧемпA".to_string(), 2), ("C на ЧемпC".to_string(), 2)]);
        // Истории нет — пометки снимаются.
        for p in &mut team {
            p.history = Loaded::Waiting;
        }
        mark_premades(&mut team);
        assert!(team.iter().all(|p| p.premade.is_none()));
    }

    /// Играют ли вместе, судим по общим играм с одним исходом. В Арене побеждает сразу
    /// половина игроков — там это ничего не значит; в форму такие игры входят.
    #[test]
    fn arena_games_do_not_make_premades() {
        let arena = MatchSummary { id: "RU_1".into(), queue_id: 1750, ..played(1, true, false) };
        let solo = MatchSummary { id: "RU_2".into(), ..played(1, true, false) };
        let history = PlayHistory::from_matches(&[arena, solo], 0, &HashMap::new());
        assert_eq!(history.games, [("RU_2".to_string(), true)]);
        assert_eq!((history.form.games, history.form.wins), (2, 2));
    }

    /// Общие игры — новые первыми, каждая один раз, не больше [`MET_GAMES_SHOWN`].
    #[test]
    fn encounters_keep_recent_games() {
        let mut meetings: Vec<Meeting> = (0..15).map(|i| meeting(&format!("RU_{i}"), 100 + i, i % 2 == 0, true)).collect();
        meetings.push(meeting("RU_14", 114, true, true)); // та же игра со второго аккаунта
        let mut broken = meeting("RU_99", 50, true, true);
        broken.summary = None;
        meetings.push(broken);
        let met = Encounters::from_meetings(&meetings).unwrap();
        assert_eq!(met.games(), 16, "повреждённая запись считается, но в список не попадает");
        let ids: Vec<&str> = met.recent.iter().map(|g| g.summary.id.as_str()).collect();
        assert_eq!(ids.len(), MET_GAMES_SHOWN);
        assert_eq!(ids[..3], ["RU_14", "RU_13", "RU_12"]);
        let first = &met.recent[0];
        assert!(first.same_team && first.won && first.champion == "чемп 114", "{first:?}");
        assert_eq!(days_ago(first.summary.played_at, 114 + 86_400 * 2), "2 дн. назад");
    }

    #[test]
    fn encounters_count_each_game_once() {
        let meetings = [
            meeting("RU_1", 100, true, true),
            meeting("RU_1", 100, true, true), // та же игра в архиве второго аккаунта
            meeting("RU_2", 300, false, false),
            meeting("RU_3", 200, true, false),
        ];
        let met = Encounters::from_meetings(&meetings).unwrap();
        assert_eq!((met.with, met.with_wins), (2, 1));
        assert_eq!((met.against, met.against_wins), (1, 0));
        assert_eq!(met.games(), 3);
        assert_eq!(met.mark(), "↺3");
        assert_eq!((met.last_at, met.last_account.as_str(), met.last_champion.as_str()), (300, "main#300", "чемп 300"));
        let text = met.describe(300 + 86_400 * 5);
        assert!(text.starts_with("Уже встречались: 3 игры, в вашей команде — "), "{text}");
        assert!(text.contains("5 дн. назад"), "{text}");
        assert!(Encounters::from_meetings(&[]).is_none());
    }

    #[test]
    fn games_count_declension() {
        assert_eq!(games_count(1), "1 игра");
        assert_eq!(games_count(3), "3 игры");
        assert_eq!(games_count(11), "11 игр");
        assert_eq!(games_count(22), "22 игры");
        assert_eq!(games_count(25), "25 игр");
    }

    #[test]
    fn smurf_needs_low_level_and_high_solo_winrate() {
        use crate::riot::{Division, RankedStats, Tier};
        let profile = |level, wins, losses| PlayerProfile {
            profile_icon_id: 1,
            summoner_level: level,
            ranked: RankedQueues {
                solo: Some(RankedStats {
                    tier: Tier::Gold,
                    division: Division::Two,
                    lp: 10,
                    wins,
                    losses,
                }),
                flex: None,
            },
        };
        // Новый аккаунт, 70% побед за 30 игр.
        let hint = smurf_hint(Some(&profile(35, 21, Some(9)))).unwrap();
        assert!(hint.contains("уровень 35") && hint.contains("70% побед в solo/duo за 30 игр"), "{hint}");
        // Тот же винрейт на старом аккаунте — нет.
        assert_eq!(smurf_hint(Some(&profile(300, 21, Some(9)))), None);
        // Новый, но винрейт обычный — нет.
        assert_eq!(smurf_hint(Some(&profile(35, 16, Some(14)))), None);
        // Мало игр (8 из 10) — рано судить.
        assert_eq!(smurf_hint(Some(&profile(35, 8, Some(2)))), None);
        // Поражения скрыты — не знаем винрейт, ничего не утверждаем.
        assert_eq!(smurf_hint(Some(&profile(35, 40, None))), None);
        // Без ранга в solo/duo и без профиля — тоже нет.
        let unranked = PlayerProfile {
            profile_icon_id: 1,
            summoner_level: 20,
            ranked: RankedQueues::default(),
        };
        assert_eq!(smurf_hint(Some(&unranked)), None);
        assert_eq!(smurf_hint(None), None);
    }
}
