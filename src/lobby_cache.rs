//! Что наблюдатель за лобби помнит между опросами клиента: этап, состав обеих команд и всё,
//! что загружено про игроков, — ранги, последние игры, прошлые встречи.
//!
//! Каждую часть данных загружает своя фоновая задача (см. `Worker::run_lobby_job` в backend.rs) и
//! кладёт ответ в [`PlayerStore`]. Как только что-то пришло, наблюдатель просыпается и
//! показывает это, не дожидаясь остальных. Здесь — только решения: что пора загрузить, когда
//! повторить после сбоя и когда данные устарели. Сети и базы тут нет, поэтому всё это
//! проверяется тестами.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::clash::position_order;
use crate::error::{AppError, AppResult};
use crate::lcu::models::ChatParticipant;
use crate::lcu::riot_client::RiotClientAuth;
use crate::lobby::{
    self, Encounters, LiveGame, Loaded, LobbyPhase, LobbyPlayer, LobbyState, Meeting, PlayHistory, PlayerProfile,
};
use crate::riot::{MatchSummary, RankedQueues, RankedStats, RiotId};
use crate::storage::same_riot_id;

/// После стольких неудач подряд вместо «загружаю…» показываем «нет данных». Попытки на этом
/// не кончаются: данные ещё могут прийти.
const SHOWN_FAILURES: u32 = 3;
/// Паузы после первой, второй… неудачи; последняя — и для всех следующих.
const RETRY_PAUSES: [Duration; 3] = [Duration::from_secs(3), Duration::from_secs(10), Duration::from_secs(30)];
/// Пауза, когда скорый повтор ничего не даст: такого игрока нет или ключ не подходит.
const HOPELESS_PAUSE: Duration = Duration::from_secs(10 * 60);

/// Игроков в команде в обычной игре.
const TEAM_SIZE: usize = 5;
/// Сколько раз спрашивать у клиента состав команд, пока в ответе не все десять. В режимах
/// без двух команд по пять их и не станет, поэтому попытки не бесконечные.
const SESSION_TRIES: u32 = 30;

// ---------------------------------------------------------------------------
// Загрузка одной части данных
// ---------------------------------------------------------------------------

/// Загрузка одной части данных игрока: что уже есть, ждём ли ответа, когда пробовать снова.
#[derive(Debug)]
pub struct Fetch<T> {
    value: Option<T>,
    /// Запрос отправлен, ответа ещё нет.
    running: bool,
    /// Значение есть, но его пора обновить. Пока новое не пришло, показываем прежнее.
    stale: bool,
    /// Неудачи подряд.
    failures: u32,
    /// Раньше этого момента не пробуем.
    retry_at: Option<Instant>,
}

// Вручную, а не derive: derive потребовал бы Default и от самого `T`.
impl<T> Default for Fetch<T> {
    fn default() -> Self {
        Self {
            value: None,
            running: false,
            stale: false,
            failures: 0,
            retry_at: None,
        }
    }
}

impl<T> Fetch<T> {
    /// Пора загружать? Если да — сразу отмечает, что загрузка идёт, и второй раз не начнёт.
    pub fn start(&mut self, now: Instant) -> bool {
        let wanted = self.value.is_none() || self.stale;
        if self.running || !wanted || self.retry_at.is_some_and(|at| now < at) {
            return false;
        }
        self.running = true;
        self.stale = false;
        true
    }

    /// Ответ пришёл. Если данные успели устареть, пока запрос шёл, `stale` остаётся — и они
    /// загрузятся ещё раз.
    pub fn finish(&mut self, result: AppResult<T>, now: Instant) {
        self.running = false;
        match result {
            Ok(value) => {
                self.value = Some(value);
                self.failures = 0;
                self.retry_at = None;
            }
            Err(error) => {
                self.failures += 1;
                if is_hopeless(&error) {
                    self.failures = self.failures.max(SHOWN_FAILURES);
                }
                self.stale = true;
                self.retry_at = Some(now + retry_pause(&error, self.failures));
            }
        }
    }

    /// Данные устарели — при первой возможности загрузить заново.
    pub fn expire(&mut self) {
        self.stale = true;
        self.failures = 0;
        self.retry_at = None;
    }

    /// Прошлая попытка не удалась: о повторном сбое писать в журнал незачем.
    pub fn failing(&self) -> bool {
        self.failures > 0
    }

    pub fn ready(&self) -> Option<&T> {
        self.value.as_ref()
    }

    /// Что показать в окне.
    pub fn shown(&self) -> Loaded<&T> {
        match &self.value {
            Some(value) => Loaded::Ready(value),
            None if self.failures >= SHOWN_FAILURES => Loaded::Failed,
            None => Loaded::Waiting,
        }
    }
}

/// Скорый повтор ничего не даст: такого игрока нет или не подходит API-ключ.
fn is_hopeless(error: &AppError) -> bool {
    matches!(
        error,
        AppError::AccountNotFound | AppError::BadRequest | AppError::InvalidApiKey | AppError::MissingApiKey
    )
}

/// Через сколько пробовать снова после `failures`-й неудачи подряд.
fn retry_pause(error: &AppError, failures: u32) -> Duration {
    match error {
        AppError::RateLimited { retry_after_secs } => Duration::from_secs(retry_after_secs + 1),
        error if is_hopeless(error) => HOPELESS_PAUSE,
        _ => {
            let index = (failures.max(1) - 1) as usize;
            RETRY_PAUSES[index.min(RETRY_PAUSES.len() - 1)]
        }
    }
}

// ---------------------------------------------------------------------------
// Данные игроков
// ---------------------------------------------------------------------------

/// Всё, что загружаем про одного игрока.
#[derive(Debug, Default)]
pub struct PlayerData {
    /// Riot ID, уровень и ранги — из клиента League.
    pub profile: Fetch<(Option<RiotId>, PlayerProfile)>,
    /// Последние игры — из клиента League.
    pub matches: Fetch<Vec<MatchSummary>>,
    /// Ранги вместе с поражениями — из Riot API: клиент поражения чужих аккаунтов скрывает,
    /// а без них нет ни винрейта, ни пометки «смурф?».
    pub full_ranks: Fetch<RankedQueues>,
    /// Прошлые встречи — из архива игр; `None` внутри — не встречались.
    pub met: Fetch<Option<Encounters>>,
}

impl PlayerData {
    fn expire(&mut self) {
        self.profile.expire();
        self.matches.expire();
        self.full_ranks.expire();
        self.met.expire();
    }

    /// Кого спрашивать у Riot API про поражения. `None` — незачем, рано или уже спросили.
    fn start_full_ranks(&mut self, now: Instant) -> Option<RiotId> {
        let (id, profile) = self.profile.ready()?;
        let id = id.clone()?;
        (profile.ranked.has_hidden_losses() && self.full_ranks.start(now)).then_some(id)
    }

    /// Ранги из клиента, дополненные поражениями из Riot API.
    fn ranks(&self, from_client: &RankedQueues) -> RankedQueues {
        match self.full_ranks.ready() {
            Some(full) => RankedQueues {
                solo: newer_rank(from_client.solo.as_ref(), full.solo.as_ref()),
                flex: newer_rank(from_client.flex.as_ref(), full.flex.as_ref()),
            },
            None => from_client.clone(),
        }
    }
}

/// Ранг из Riot API полнее (в нём есть поражения), но бывает старее: после игры клиент
/// узнаёт новые LP раньше. Побед в клиенте больше — верим клиенту.
fn newer_rank(client: Option<&RankedStats>, api: Option<&RankedStats>) -> Option<RankedStats> {
    match (client, api) {
        (Some(client), Some(api)) if client.wins > api.wins => Some(client.clone()),
        (client, api) => api.or(client).cloned(),
    }
}

#[derive(Default)]
struct Players {
    by_puuid: HashMap<String, PlayerData>,
    /// Архив уже ищет прошлые встречи (см. [`PlayerStore::start_meetings`]).
    searching: bool,
}

/// Данные игроков лобби. Клоны — указатели на одно и то же: их держат фоновые задачи,
/// которые приносят ответы.
#[derive(Clone, Default)]
pub struct PlayerStore {
    players: Arc<Mutex<Players>>,
    /// Звонок для наблюдателя: пришёл ответ или данные устарели.
    changed: Arc<Notify>,
}

impl PlayerStore {
    fn lock(&self) -> MutexGuard<'_, Players> {
        // Err — другой поток запаниковал, держа замок. Данные при этом целы.
        self.players.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Ждёт, пока что-нибудь изменится. Звонок, прозвеневший раньше, не теряется.
    pub async fn changed(&self) {
        self.changed.notified().await;
    }

    fn with<R>(&self, puuid: &str, f: impl FnOnce(&mut PlayerData) -> R) -> R {
        f(self.lock().by_puuid.entry(puuid.to_string()).or_default())
    }

    /// Кладёт ответ. Игрока уже забыли (лобби кончилось) — ответ никому не нужен.
    pub fn finish(&self, puuid: &str, f: impl FnOnce(&mut PlayerData)) {
        if let Some(data) = self.lock().by_puuid.get_mut(puuid) {
            f(data);
        }
        self.changed.notify_one();
    }

    /// Прошла игра (или появился новый API-ключ): всё загруженное пора обновить.
    pub fn expire(&self) {
        self.lock().by_puuid.values_mut().for_each(PlayerData::expire);
        self.changed.notify_one();
    }

    /// В архиве появились новые игры — пересчитать прошлые встречи.
    pub fn expire_meetings(&self) {
        self.lock().by_puuid.values_mut().for_each(|data| data.met.expire());
        self.changed.notify_one();
    }

    fn keep_only(&self, players: &[LobbyPlayer]) {
        self.lock().by_puuid.retain(|puuid, _| players.iter().any(|p| p.puuid == *puuid));
    }

    fn clear(&self) {
        self.lock().by_puuid.clear();
    }

    /// Кого искать в архиве: (PUUID, Riot ID). Поиск читает весь архив, поэтому ищем всех
    /// сразу и по одному поиску за раз: кто появился, пока он идёт, попадёт в следующий.
    fn start_meetings<'a>(&self, players: impl Iterator<Item = &'a LobbyPlayer>, now: Instant) -> Vec<(String, RiotId)> {
        let mut store = self.lock();
        if store.searching {
            return Vec::new();
        }
        let mut wanted = Vec::new();
        for player in players {
            let data = store.by_puuid.entry(player.puuid.clone()).or_default();
            let id = player.riot_id.clone().or_else(|| data.profile.ready()?.0.clone());
            // Сначала имя: без него начинать поиск не с чем.
            if let Some(id) = id
                && data.met.start(now)
            {
                wanted.push((player.puuid.clone(), id));
            }
        }
        store.searching = !wanted.is_empty();
        wanted
    }

    /// Ответ архива на [`Job::Meetings`]: строки про всех, о ком спрашивали.
    pub fn finish_meetings(&self, asked: &[(String, RiotId)], found: &AppResult<Vec<(RiotId, Meeting)>>, now: Instant) {
        let mut store = self.lock();
        store.searching = false;
        for (puuid, id) in asked {
            let Some(data) = store.by_puuid.get_mut(puuid) else { continue };
            let met = found.as_ref().map_err(Clone::clone).map(|rows| {
                let mine: Vec<Meeting> =
                    rows.iter().filter(|(who, _)| same_riot_id(who, id)).map(|(_, meeting)| meeting.clone()).collect();
                Encounters::from_meetings(&mine)
            });
            data.met.finish(met, now);
        }
        drop(store);
        self.changed.notify_one();
    }
}

/// Что загрузить про игроков лобби прямо сейчас.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// Riot ID, уровень и ранги — из клиента League. `is_self` — это аккаунт из клиента.
    Profile { puuid: String, is_self: bool },
    /// Последние игры — из клиента League.
    History { puuid: String },
    /// Ранги вместе с поражениями — из Riot API.
    FullRanks { puuid: String, riot_id: RiotId },
    /// Прошлые встречи — из архива игр: (PUUID, Riot ID) каждого.
    Meetings(Vec<(String, RiotId)>),
}

// ---------------------------------------------------------------------------
// Лобби целиком
// ---------------------------------------------------------------------------

/// Что наблюдатель за лобби помнит между опросами.
#[derive(Default)]
pub struct LobbyCache {
    /// Порт и токен Riot Client (из аргументов LeagueClientUx.exe).
    pub riot_client: Option<RiotClientAuth>,
    /// Участники чата выбора чемпионов — из последнего удачного ответа.
    pub chat: Vec<ChatParticipant>,
    pub my_puuid: Option<String>,
    /// id чемпиона → название (на языке клиента).
    pub champions: HashMap<i32, String>,
    pub phase: LobbyPhase,
    pub queue_id: i32,
    /// Группа или своя команда. С загрузки игры здесь та команда, что была в выборе
    /// чемпионов, — пока клиент не назовёт обе (см. [`Self::set_teams`]).
    pub players: Vec<LobbyPlayer>,
    pub enemies: Vec<LobbyPlayer>,
    /// Почему имён может не хватать.
    pub problem: Option<AppError>,
    /// Игра, которая сейчас идёт (узнаём один раз за игру).
    pub live: Option<LiveGame>,
    /// На прошлом опросе шла игра.
    pub game_running: bool,
    /// Игра только что закончилась — пора обновить аккаунт (забирает `watch_lobby`).
    pub game_ended: bool,
    /// Сколько раз уже спрашивали состав команд и всё ли в нём было: десять игроков, у
    /// каждого — чемпион.
    session_tries: u32,
    full_teams: bool,
    /// Сколько ошибок клиента подряд.
    pub failures: u32,
    store: PlayerStore,
}

impl LobbyCache {
    pub fn new(store: PlayerStore) -> Self {
        Self {
            store,
            ..Self::default()
        }
    }

    /// Клиент закрыли — забываем всё.
    pub fn forget_client(&mut self) {
        self.store.clear();
        *self = Self::new(self.store.clone());
    }

    /// Новый этап по ответу клиента; `None` — клиент долго не отвечает.
    ///
    /// Здесь же решается, что забыть. Клиент переходит из игры прямо в новое лобби, без
    /// «вы не в лобби», поэтому данные прошлой игры сбрасываем сами: когда игра кончилась и
    /// когда начался новый выбор чемпионов.
    pub fn enter(&mut self, raw_phase: Option<&str>) {
        if let Some(raw) = raw_phase {
            let running = LobbyPhase::game_running(raw);
            if self.game_running && !running {
                self.game_ended = true;
                self.store.expire();
            }
            self.game_running = running;
        }
        let phase = raw_phase.map_or(LobbyPhase::Idle, LobbyPhase::from_gameflow);
        let changed = phase != std::mem::replace(&mut self.phase, phase);
        if !self.game_running || phase == LobbyPhase::Idle {
            self.live = None;
            self.enemies.clear();
            self.session_tries = 0;
            self.full_teams = false;
        }
        if !changed {
            return;
        }
        match phase {
            // Своя команда остаётся из выбора чемпионов.
            LobbyPhase::InGame => {}
            LobbyPhase::ChampSelect => {
                // `players` — пока ещё группа: её данные обновим, остальных забываем.
                self.store.keep_only(&self.players);
                self.store.expire();
                self.players.clear();
                self.chat.clear();
            }
            LobbyPhase::Party | LobbyPhase::Queue => self.players.clear(),
            LobbyPhase::Idle | LobbyPhase::NoClient => {
                self.players.clear();
                self.chat.clear();
                self.queue_id = 0;
                self.store.clear();
            }
        }
    }

    /// Спросить у клиента, что за игра и кто в ней? Да, пока не знаем всех десятерых.
    pub fn wants_session(&mut self) -> bool {
        let wanted = self.live.is_none() || (!self.full_teams && self.session_tries < SESSION_TRIES);
        self.session_tries += u32::from(wanted);
        wanted
    }

    /// Обе команды из сессии игры — у всех есть чемпион и линия, скрытых нет.
    pub fn set_teams(&mut self, mut mine: Vec<LobbyPlayer>, enemies: Vec<LobbyPlayer>) {
        if enemies.len() < self.enemies.len() {
            return; // прошлый ответ был полнее
        }
        self.full_teams = mine.len() == TEAM_SIZE
            && enemies.len() == TEAM_SIZE
            && mine.iter().chain(&enemies).all(|p| p.champion_id > 0);
        self.enemies = enemies;
        // Больше пяти — это не одна команда (особые режимы): оставляем, кого знали.
        if mine.len() > TEAM_SIZE {
            return;
        }
        // Ники из выбора чемпионов уже известны; чемпион и линия оттуда же — пока клиент их
        // не назвал. Кого он сейчас не назвал вовсе — остаётся.
        for known in std::mem::take(&mut self.players) {
            if let Some(player) = mine.iter_mut().find(|p| p.puuid == known.puuid) {
                player.riot_id = known.riot_id;
                player.position = player.position.or(known.position);
                if player.champion_id <= 0 {
                    player.champion_id = known.champion_id;
                }
            } else if !known.puuid.is_empty() && mine.len() < TEAM_SIZE {
                mine.push(LobbyPlayer { hidden: false, ..known });
            }
        }
        mine.sort_by_key(|p| position_order(p.position));
        self.players = mine;
    }

    fn is_me(&self, player: &LobbyPlayer) -> bool {
        self.my_puuid.as_deref() == Some(player.puuid.as_str())
    }

    /// Что пора загрузить. Каждая часть отмечается начатой, поэтому второй раз её не вернём,
    /// пока не придёт ответ. Сначала имена и ранги, потом игры; противники — раньше своих.
    pub fn jobs(&self, has_api_key: bool, now: Instant) -> Vec<Job> {
        // После игры состав прежний: свежие данные понадобятся уже следующему лобби.
        let game_over = self.phase == LobbyPhase::InGame && !self.game_running;
        if game_over || self.my_puuid.is_none() {
            return Vec::new();
        }
        let players: Vec<&LobbyPlayer> =
            self.enemies.iter().chain(&self.players).filter(|p| !p.puuid.is_empty()).collect();
        let mut jobs = Vec::new();
        for player in &players {
            if self.store.with(&player.puuid, |data| data.profile.start(now)) {
                jobs.push(Job::Profile {
                    puuid: player.puuid.clone(),
                    is_self: self.is_me(player),
                });
            }
        }
        // Кого клиент скрывает, про тех последние игры не смотрим — до экрана загрузки.
        for player in players.iter().filter(|p| !p.hidden) {
            if self.store.with(&player.puuid, |data| data.matches.start(now)) {
                jobs.push(Job::History {
                    puuid: player.puuid.clone(),
                });
            }
        }
        if has_api_key {
            for player in &players {
                if let Some(riot_id) = self.store.with(&player.puuid, |data| data.start_full_ranks(now)) {
                    jobs.push(Job::FullRanks {
                        puuid: player.puuid.clone(),
                        riot_id,
                    });
                }
            }
        }
        let others = players.iter().copied().filter(|p| !self.is_me(p));
        let meetings = self.store.start_meetings(others, now);
        if !meetings.is_empty() {
            jobs.push(Job::Meetings(meetings));
        }
        jobs
    }

    /// Состояние для окна: состав лобби и всё, что уже загрузилось.
    pub fn state(&self) -> LobbyState {
        let mut players: Vec<LobbyPlayer> = self.players.iter().map(|p| self.filled(p)).collect();
        let mut enemies: Vec<LobbyPlayer> = self.enemies.iter().map(|p| self.filled(p)).collect();
        // В группе и так все вместе: кто с кем пришёл, отмечаем с выбора чемпионов.
        if matches!(self.phase, LobbyPhase::ChampSelect | LobbyPhase::InGame) {
            lobby::mark_premades(&mut players);
        }
        lobby::mark_premades(&mut enemies);
        LobbyState {
            phase: self.phase,
            queue_id: self.queue_id,
            players,
            problem: self.problem.clone(),
            game: self.live.clone(),
            enemies,
        }
    }

    /// Игрок вместе с тем, что про него загружено.
    fn filled(&self, player: &LobbyPlayer) -> LobbyPlayer {
        let mut player = player.clone();
        player.is_self |= self.is_me(&player);
        player.champion = lobby::champion_name(player.champion_id, &self.champions);
        if player.puuid.is_empty() {
            return player;
        }
        self.store.with(&player.puuid, |data| {
            if player.riot_id.is_none() {
                player.riot_id = data.profile.ready().and_then(|(id, _)| id.clone());
            }
            player.profile = data.profile.shown().map(|(_, profile)| PlayerProfile {
                ranked: data.ranks(&profile.ranked),
                ..profile.clone()
            });
            if !player.hidden {
                player.history = data
                    .matches
                    .shown()
                    .map(|matches| PlayHistory::from_matches(matches, player.champion_id, &self.champions));
            }
            player.met = data.met.ready().cloned().flatten();
        });
        player
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riot::{Division, PlayerStats, Tier};

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn fetch_retries_and_finally_admits_there_is_no_data() {
        let start = Instant::now();
        let mut fetch = Fetch::<i32>::default();
        assert!(fetch.start(start));
        assert!(!fetch.start(start), "запрос уже идёт");
        assert!(!fetch.failing());
        fetch.finish(Err(AppError::LcuNotReady), start);
        assert!(fetch.failing());
        assert!(!fetch.start(start), "сразу не повторяем");
        assert_eq!(fetch.shown(), Loaded::Waiting);

        let mut now = start;
        for pause in [3, 10] {
            now += pause * SECOND;
            assert!(!fetch.start(now - SECOND));
            assert!(fetch.start(now));
            fetch.finish(Err(AppError::LcuNotReady), now);
        }
        assert_eq!(fetch.shown(), Loaded::Failed, "третья неудача — «нет данных»");
        // Пробовать не перестаём, но «загружаю…» уже не возвращается.
        assert!(!fetch.start(now + 29 * SECOND));
        assert!(fetch.start(now + 30 * SECOND));
        assert_eq!(fetch.shown(), Loaded::Failed);
        fetch.finish(Ok(7), now);
        assert_eq!(fetch.shown(), Loaded::Ready(&7));
        assert!(!fetch.start(now + 3600 * SECOND), "загружено — больше не спрашиваем");
    }

    #[test]
    fn stale_data_stays_on_screen_until_replaced() {
        let now = Instant::now();
        let mut fetch = Fetch::default();
        assert!(fetch.start(now));
        fetch.finish(Ok(1), now);
        fetch.expire();
        assert_eq!(fetch.shown(), Loaded::Ready(&1));
        assert!(fetch.start(now));
        // Пока шёл запрос, данные устарели ещё раз (кончилась игра): этот ответ уже старый.
        fetch.expire();
        fetch.finish(Ok(2), now);
        assert_eq!(fetch.shown(), Loaded::Ready(&2));
        assert!(fetch.start(now), "загружаем ещё раз");
        // Обновить не вышло — остаётся прежнее, а повтор — после паузы.
        fetch.finish(Err(AppError::LcuNotReady), now);
        assert_eq!(fetch.shown(), Loaded::Ready(&2));
        assert!(!fetch.start(now));
        assert!(fetch.start(now + 3 * SECOND));
    }

    #[test]
    fn some_errors_are_not_worth_a_quick_retry() {
        let now = Instant::now();
        let after = |error: AppError| {
            let mut fetch = Fetch::<i32>::default();
            fetch.start(now);
            fetch.finish(Err(error), now);
            fetch
        };
        let mut missing = after(AppError::AccountNotFound);
        assert_eq!(missing.shown(), Loaded::Failed, "такого игрока нет — ждать нечего");
        assert!(!missing.start(now + 60 * SECOND));
        assert!(!after(AppError::InvalidApiKey).start(now + 60 * SECOND));
        // Лимит Riot API — столько, сколько он попросил.
        let limited = || after(AppError::RateLimited { retry_after_secs: 20 });
        assert!(!limited().start(now + 20 * SECOND));
        assert!(limited().start(now + 21 * SECOND));
    }

    #[test]
    fn the_newer_rank_wins() {
        let rank = |lp, wins, losses| RankedStats { tier: Tier::Gold, division: Division::Two, lp, wins, losses };
        let (client, api) = (rank(40, 100, None), rank(40, 100, Some(90)));
        assert_eq!(newer_rank(Some(&client), Some(&api)), Some(api.clone()), "в Riot API есть поражения");
        // После победы клиент уже знает новые LP, а ответ Riot API — ещё прошлый.
        let fresh = rank(59, 101, None);
        assert_eq!(newer_rank(Some(&fresh), Some(&api)), Some(fresh.clone()));
        assert_eq!(newer_rank(Some(&client), None), Some(client));
        assert_eq!(newer_rank(None, Some(&api)), Some(api));
        assert_eq!(newer_rank(None, None), None);
    }

    fn lobby_cache() -> LobbyCache {
        LobbyCache {
            my_puuid: Some("me".into()),
            ..LobbyCache::new(PlayerStore::default())
        }
    }

    fn team(puuids: &[&str]) -> Vec<LobbyPlayer> {
        puuids.iter().map(|p| LobbyPlayer::new(p.to_string())).collect()
    }

    /// То же, но все уже с чемпионами — так клиент называет команды в игре.
    fn picked(puuids: &[&str]) -> Vec<LobbyPlayer> {
        team(puuids).into_iter().map(|p| LobbyPlayer { champion_id: 64, ..p }).collect()
    }

    /// Профиль: ник — как PUUID, поражения известны только у своего аккаунта.
    fn profile(puuid: &str, is_self: bool) -> (Option<RiotId>, PlayerProfile) {
        let solo = RankedStats {
            tier: Tier::Gold,
            division: Division::Two,
            lp: 40,
            wins: 30,
            losses: is_self.then_some(20),
        };
        let profile = PlayerProfile {
            profile_icon_id: 1,
            summoner_level: 100,
            ranked: RankedQueues { solo: Some(solo), flex: None },
        };
        (RiotId::parse(&format!("{puuid}#RU1")).ok(), profile)
    }

    fn game(id: &str, champion_id: i32) -> MatchSummary {
        MatchSummary {
            id: id.into(),
            win: true,
            remake: false,
            queue_id: 420,
            played_at: 0,
            duration_secs: 1800,
            stats_version: crate::riot::models::MATCH_STATS_VERSION,
            me: PlayerStats { champion_id, ..PlayerStats::default() },
        }
    }

    /// Выполняет одно задание, как это сделала бы фоновая задача, и называет его.
    fn run(store: &PlayerStore, job: Job, now: Instant) -> String {
        match job {
            Job::Profile { puuid, is_self } => {
                store.finish(&puuid, |data| data.profile.finish(Ok(profile(&puuid, is_self)), now));
                format!("ранг {puuid}")
            }
            Job::History { puuid } => {
                store.finish(&puuid, |data| data.matches.finish(Ok(vec![game("g1", 64), game("g2", 64)]), now));
                format!("игры {puuid}")
            }
            Job::FullRanks { puuid, .. } => {
                let ranked = profile(&puuid, true).1.ranked;
                store.finish(&puuid, |data| data.full_ranks.finish(Ok(ranked), now));
                format!("поражения {puuid}")
            }
            Job::Meetings(asked) => {
                store.finish_meetings(&asked, &Ok(Vec::new()), now);
                let names: Vec<&str> = asked.iter().map(|(puuid, _)| puuid.as_str()).collect();
                format!("встречи {}", names.join(" "))
            }
        }
    }

    /// Выполняет всё, что лобби просит загрузить, пока просить станет нечего.
    fn load(cache: &LobbyCache, now: Instant) -> Vec<String> {
        let mut done = Vec::new();
        loop {
            let jobs = cache.jobs(true, now);
            if jobs.is_empty() {
                return done;
            }
            done.extend(jobs.into_iter().map(|job| run(&cache.store, job, now)));
        }
    }

    /// Группа из двоих: что загружается про неё целиком.
    const PARTY: [&str; 6] = ["ранг me", "ранг friend", "игры me", "игры friend", "поражения friend", "встречи friend"];

    /// Клиент переходит из игры прямо в новое лобби, без «вы не в лобби». Ранги и встречи
    /// всё равно должны обновиться: после игры, когда она записана в архив, и перед новой.
    #[test]
    fn data_is_refreshed_between_games_in_a_row() {
        let now = Instant::now();
        let mut cache = lobby_cache();
        let party = |cache: &mut LobbyCache, phase: &str| {
            cache.enter(Some(phase));
            cache.players = team(&["me", "friend"]);
            load(cache, now)
        };
        assert_eq!(party(&mut cache, "Lobby"), PARTY);
        assert!(party(&mut cache, "Matchmaking").is_empty(), "уже загружено");
        assert!(party(&mut cache, "ReadyCheck").is_empty());
        assert_eq!(party(&mut cache, "ChampSelect"), PARTY, "перед игрой — свежие");

        cache.enter(Some("GameStart"));
        cache.set_teams(team(&["me", "friend"]), team(&["foe"]));
        assert_eq!(load(&cache, now), ["ранг foe", "игры foe", "поражения foe", "встречи foe"]);
        for phase in ["InProgress", "WaitingForStats", "PreEndOfGame"] {
            cache.enter(Some(phase));
            assert!(!cache.game_ended && load(&cache, now).is_empty(), "{phase}");
        }

        cache.enter(Some("EndOfGame"));
        assert!(std::mem::take(&mut cache.game_ended));
        assert!(cache.enemies.is_empty());
        assert!(load(&cache, now).is_empty(), "на экране итогов грузить незачем");
        assert!(cache.state().players[1].profile.ready().is_some(), "но своя команда ещё видна");

        assert_eq!(party(&mut cache, "Lobby"), PARTY, "следующее лобби — заново");
        // Игра записана в архив, клиент узнал новые LP (см. `refresh_after_game`).
        cache.store.expire();
        assert_eq!(load(&cache, now), PARTY);
        cache.store.expire_meetings();
        assert_eq!(load(&cache, now), ["встречи friend"]);
        assert!(!cache.game_ended);
    }

    /// Прошлые соперники забываются, а уход из лобби стирает всех.
    #[test]
    fn strangers_are_forgotten() {
        let now = Instant::now();
        let mut cache = lobby_cache();
        cache.enter(Some("InProgress"));
        cache.set_teams(team(&["me", "friend"]), team(&["foe"]));
        load(&cache, now);
        let known = |cache: &LobbyCache| {
            let mut list: Vec<String> = cache.store.lock().by_puuid.keys().cloned().collect();
            list.sort();
            list
        };
        assert_eq!(known(&cache), ["foe", "friend", "me"]);
        cache.enter(Some("Lobby"));
        cache.players = team(&["me", "friend"]);
        cache.enter(Some("ChampSelect"));
        assert_eq!(known(&cache), ["friend", "me"]);
        cache.enter(Some("None"));
        assert!(known(&cache).is_empty());
        // Ответ старой задачи пришёл, когда лобби уже нет, — выбрасываем.
        cache.store.finish("friend", |_| panic!("игрока уже забыли"));
        assert!(known(&cache).is_empty());
    }

    /// Соло/дуо, выбор чемпионов: про скрытых союзников — только ник, ранг и встречи.
    /// Игры, чемпионы и пати — с экрана загрузки, когда игроков видят все.
    #[test]
    fn hidden_allies_open_up_on_the_loading_screen() {
        let now = Instant::now();
        let mut cache = lobby_cache();
        cache.champions = HashMap::from([(64, "Ли Син".to_string())]);
        cache.enter(Some("ChampSelect"));
        cache.players = team(&["me", "ally"]);
        cache.players[1].hidden = true;
        let mut asked = load(&cache, now);
        asked.sort();
        assert_eq!(asked, ["встречи ally", "игры me", "поражения ally", "ранг ally", "ранг me"]);
        let state = cache.state();
        assert!(state.players[1].history.is_waiting() && state.players.iter().all(|p| p.premade.is_none()));
        assert_eq!(state.players[1].riot_id.as_ref().map(|id| id.game_name.as_str()), Some("ally"));

        cache.enter(Some("GameStart"));
        assert_eq!(cache.state().players.len(), 2, "пока клиент не назвал команды — прежний состав");
        let mut mine = team(&["me", "ally"]);
        mine[1].champion_id = 64;
        mine[1].position = Some(lobby::Position::Jungle);
        cache.set_teams(mine, Vec::new());
        assert_eq!(load(&cache, now), ["игры ally"], "ранги уже есть");
        let ally = &cache.state().players[0];
        assert_eq!((ally.puuid.as_str(), ally.champion.as_deref()), ("ally", Some("Ли Син")));
        let history = ally.history.ready().unwrap();
        assert_eq!((history.form.champion_games, history.habits.champions[0].1), (2, 2));
        assert!(ally.premade.is_some(), "две общие игры — пришли вместе");
    }

    /// Каждый появляется, как только загрузился; сбой одного не мешает остальным.
    #[test]
    fn players_appear_one_by_one() {
        let mut now = Instant::now();
        let mut cache = lobby_cache();
        cache.enter(Some("InProgress"));
        cache.set_teams(team(&["me"]), team(&["fast", "slow"]));
        for attempt in 1..=3 {
            for job in cache.jobs(false, now) {
                if job == (Job::History { puuid: "slow".into() }) {
                    cache.store.finish("slow", |data| data.matches.finish(Err(AppError::LcuNotReady), now));
                } else {
                    run(&cache.store, job, now);
                }
            }
            let state = cache.state();
            assert!(state.enemies[0].history.ready().is_some());
            let slow = &state.enemies[1];
            assert!(slow.profile.ready().is_some());
            assert_eq!(slow.history.is_waiting(), attempt < 3, "попытка {attempt}");
            now += 30 * SECOND;
        }
        assert_eq!(cache.state().enemies[1].history, Loaded::Failed);
        assert!(load(&cache, now).contains(&"игры slow".to_string()), "пробуем и дальше");
        assert!(cache.state().enemies[1].history.ready().is_some());
    }

    /// Поиск встреч читает весь архив — за раз идёт один, остальные ждут и уходят вместе.
    #[test]
    fn one_archive_search_at_a_time() {
        let now = Instant::now();
        let mut cache = lobby_cache();
        cache.enter(Some("Lobby"));
        cache.players = team(&["me", "a", "b", "c"]);
        let named = |puuid: &str| {
            cache.store.with(puuid, |data| data.profile.finish(Ok(profile(puuid, false)), now));
        };
        let searches = |cache: &LobbyCache| -> Vec<Vec<(String, RiotId)>> {
            let jobs = cache.jobs(false, now).into_iter();
            jobs.filter_map(|job| if let Job::Meetings(asked) = job { Some(asked) } else { None }).collect()
        };
        assert!(searches(&cache).is_empty(), "ников ещё нет");
        named("a");
        let first = searches(&cache).remove(0);
        named("b");
        named("c");
        assert!(searches(&cache).is_empty(), "первый поиск ещё идёт");
        // База не ответила — «a» попробуем позже, а «b» и «c» уходят сейчас.
        cache.store.finish_meetings(&first, &Err(AppError::Database("занята".into())), now);
        let second = searches(&cache).remove(0);
        assert_eq!(second.iter().map(|(puuid, _)| puuid.as_str()).collect::<Vec<_>>(), ["b", "c"]);
        let met = Meeting {
            match_id: "RU_1".into(),
            played_at: 5,
            account_id: 1,
            account: "main#RU1".into(),
            same_team: true,
            won: true,
            champion: "Ари".into(),
            summary: None,
        };
        let who = RiotId::parse("B#ru1").unwrap(); // регистр не важен
        cache.store.finish_meetings(&second, &Ok(vec![(who, met)]), now);
        let state = cache.state();
        let marks: Vec<Option<u32>> = state.players.iter().map(|p| p.met.as_ref().map(Encounters::games)).collect();
        assert_eq!(marks, [None, None, Some(1), None]);
    }

    #[test]
    fn teams_from_the_game_session() {
        let mut cache = lobby_cache();
        cache.enter(Some("ChampSelect"));
        cache.players = team(&["me", "ally", ""]);
        cache.players[0].champion_id = 103;
        cache.players[0].position = Some(lobby::Position::Middle);
        cache.players[1].riot_id = RiotId::parse("Из чата#RU1").ok();
        cache.players[1].hidden = true;
        cache.enter(Some("InProgress"));
        assert!(cache.wants_session());
        // Клиент пока назвал не всех и без чемпионов: известное из выбора не пропадает.
        cache.set_teams(team(&["me"]), team(&["e1", "e2"]));
        assert_eq!(cache.players.len(), 2);
        assert_eq!((cache.players[0].champion_id, cache.players[0].position), (103, Some(lobby::Position::Middle)));
        assert!(!cache.players[1].hidden && cache.players[1].riot_id.is_some());
        cache.live = Some(LiveGame::default());
        assert!(cache.wants_session(), "не все десять — спросим ещё");
        let (mine, enemies) = (["me", "ally", "a2", "a3", "a4"], ["e1", "e2", "e3", "e4", "e5"]);
        cache.set_teams(team(&mine), picked(&enemies));
        assert!(cache.wants_session(), "свои пока без чемпионов");
        cache.set_teams(picked(&mine), picked(&enemies));
        assert!(!cache.wants_session());
        assert!(cache.players.iter().all(|p| p.champion_id == 64), "ответ клиента важнее прежнего");
        assert!(cache.players[1].riot_id.is_some(), "ник из чата уже известен");
        // Пустой ответ под конец игры состав не портит.
        cache.set_teams(team(&["me"]), Vec::new());
        assert_eq!((cache.players.len(), cache.enemies.len()), (5, 5));

        // Режим без двух команд по пять: спрашиваем недолго.
        cache.enter(Some("Lobby"));
        cache.enter(Some("InProgress"));
        cache.live = Some(LiveGame::default());
        cache.set_teams(team(&["me", "b", "c", "d", "e", "f", "g", "h"]), Vec::new());
        assert!(cache.players.is_empty(), "восемь — это не команда");
        assert_eq!((0..100).filter(|_| cache.wants_session()).count(), SESSION_TRIES as usize);
    }

    /// Клиент надолго замолчал посреди игры: показывать нечего, но конец игры не пропустим.
    #[test]
    fn silent_client_does_not_lose_the_game() {
        let mut cache = lobby_cache();
        cache.enter(Some("InProgress"));
        cache.set_teams(team(&["me"]), team(&["e1"]));
        cache.enter(None);
        let state = cache.state();
        assert_eq!((state.phase, state.players.len(), state.enemies.len()), (LobbyPhase::Idle, 0, 0));
        assert!(!cache.game_ended);
        cache.enter(Some("InProgress"));
        assert!(cache.wants_session(), "состав узнаём заново");
        cache.enter(Some("EndOfGame"));
        assert!(cache.game_ended);
        cache.forget_client();
        assert_eq!(cache.state(), LobbyState::default());
    }

    #[tokio::test]
    async fn an_answer_wakes_the_watcher() {
        let store = PlayerStore::default();
        let task = store.clone();
        // Ответ пришёл раньше, чем наблюдатель начал ждать, — звонок не потерялся.
        task.finish("me", |_| {});
        assert!(tokio::time::timeout(SECOND, store.changed()).await.is_ok());
        let quiet = tokio::time::timeout(Duration::from_millis(20), store.changed()).await;
        assert!(quiet.is_err(), "без новостей не просыпаемся");
        task.expire();
        assert!(tokio::time::timeout(SECOND, store.changed()).await.is_ok());
    }
}
