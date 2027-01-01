//! HTTP-клиент LCU: запросы к 127.0.0.1. Почти все — чтение (GET). Меняют что-то в клиенте
//! только четыре действия, каждое — по команде или настройке пользователя:
//! [`LcuClient::set_background_skin`], [`LcuClient::accept_ready_check`],
//! [`LcuClient::ban_champion`] и [`LcuClient::set_spells`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use reqwest::header::ACCEPT;
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::json;
use tracing::{debug, warn};

use super::lockfile::{Lockfile, riot_client_dir};
use super::models::{
    ChatParticipant, ChatParticipants, LcuChampSelectSession, LcuChampionSummary, LcuChatRestriction, LcuClashBracket,
    LcuClashRoster, LcuClashSummary, LcuClashTournament, LcuDraft, LcuHonorProfile, LcuLeaverNotification, LcuLobby,
    LcuRankedRestriction, LcuClashRosterStats, LcuRecommendedPage, LcuRecommendedPositions, LcuScoutingChampions, LcuSkinMinimal, LcuSummonerById,
    LcuGame, LcuGameflowSession, LcuMatchHistory, LcuOwnedChampion, LcuRankedStats, LcuRegionLocale, LcuSummoner,
};
use super::riot_client::RiotClientAuth;
use crate::ban::{self, LoginInfo};
use crate::error::{AppError, AppResult};
use crate::penalty::{self, Penalty};
use crate::riot::client::encode_segment;
use crate::riot::models::FETCH_MATCHES;
use crate::riot::{
    AccountSnapshot, DataSource, Inventory, MatchSummary, OwnedChampion, OwnedSkin, RankedQueues, Region, Restriction,
    RestrictionKind, RiotId,
};

/// Сколько последних игр просить у клиента, когда обычных двадцати мало: ищем игры Clash (см.
/// [`LcuClient::clash_matches`]) или аккаунт давно не обновлялся.
pub const LCU_LONG_HISTORY: usize = 100;

/// Сколько ждём ответа клиента.
const LCU_TIMEOUT: Duration = Duration::from_secs(10);
/// Сколько ждём [`LCU_LONG_HISTORY`] игр: клиент сам скачивает их у Riot, и это ~10 с —
/// с общим пределом запрос часто обрывался перед самым ответом.
const LCU_LONG_TIMEOUT: Duration = Duration::from_secs(30);

/// Что сейчас происходит с клиентом League.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LcuStatus {
    NotRunning,
    /// Запущен, но ещё загружается или вход не выполнен.
    Loading,
    Connected {
        region: Region,
        riot_id: RiotId,
        /// PUUID в формате клиента (не Riot API).
        puuid: String,
    },
}

/// Клиент LCU. Клонирование дешёвое (внутри указатели), как у `RiotClient`.
#[derive(Clone)]
pub struct LcuClient {
    http: reqwest::Client,
    /// Где искать lockfile (см. `lockfile::candidate_dirs`). Список меняется, когда
    /// пользователь указывает папку игры в настройках, поэтому он под `RwLock`
    /// (общий для всех клонов). Внутри `Arc<[PathBuf]>`: чтобы прочитать список,
    /// копируем только указатель и сразу отпускаем замок.
    dirs: Arc<RwLock<Arc<[PathBuf]>>>,
}

impl LcuClient {
    pub fn new(dirs: Vec<PathBuf>) -> AppResult<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("lol-account-manager/", env!("CARGO_PKG_VERSION")))
            // Сертификат клиента League выпущен собственным центром сертификации Riot,
            // и стандартную проверку он не проходит (нет имени 127.0.0.1 в нужном поле).
            // Поэтому проверку отключаем — но ТОЛЬКО в этом клиенте, который ходит
            // исключительно на 127.0.0.1 (адрес собираем сами, см. get_json).
            // Подменить сервер на 127.0.0.1 может лишь программа на этом же компьютере,
            // а она и так может прочитать lockfile с паролем.
            .tls_danger_accept_invalid_certs(true)
            // Никаких прокси (иначе пароль из lockfile мог бы уйти на прокси-сервер)
            // и никаких перенаправлений на другие адреса.
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(LCU_TIMEOUT)
            .build()?;
        Ok(Self {
            http,
            dirs: Arc::new(RwLock::new(dirs.into())),
        })
    }

    /// Новый список папок (пользователь сменил папку игры). Видно всем клонам.
    pub fn set_dirs(&self, dirs: Vec<PathBuf>) {
        *self.dirs.write().unwrap_or_else(PoisonError::into_inner) = dirs.into();
    }

    fn current_dirs(&self) -> Arc<[PathBuf]> {
        Arc::clone(&self.dirs.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Состояние клиента для индикатора в окне. Ошибки сводятся к трём состояниям.
    pub async fn status(&self) -> LcuStatus {
        let region = match self.region().await {
            Ok(region) => region,
            Err(AppError::LcuNotRunning) => return LcuStatus::NotRunning,
            Err(_) => return LcuStatus::Loading,
        };
        match self.current_summoner().await {
            Ok(me) if !me.game_name.is_empty() => LcuStatus::Connected {
                region,
                riot_id: RiotId {
                    game_name: me.game_name,
                    tag_line: me.tag_line,
                },
                puuid: me.puuid,
            },
            Err(AppError::LcuNotRunning) => LcuStatus::NotRunning,
            _ => LcuStatus::Loading,
        }
    }

    /// Сервер, к которому подключён клиент.
    pub async fn region(&self) -> AppResult<Region> {
        let locale: LcuRegionLocale = self
            .get_json("/riotclient/region-locale")
            .await?
            .ok_or(AppError::LcuNotReady)?;
        Region::from_lcu(&locale.region).ok_or(AppError::UnknownRegion(locale.region))
    }

    /// Аккаунт, в который выполнен вход.
    pub async fn current_summoner(&self) -> AppResult<LcuSummoner> {
        self.get_json("/lol-summoner/v1/current-summoner")
            .await?
            .ok_or(AppError::LcuNotLoggedIn)
    }

    /// Кто вошёл в клиент и забанен ли он (см. ban.rs). Сначала спрашиваем клиент League;
    /// с забаненным аккаунтом он может и не запуститься — тогда Riot Client.
    pub async fn login_info(&self, now: i64) -> AppResult<LoginInfo> {
        let dirs = self.current_dirs();
        let league = self.user_info(&dirs, "/lol-rso-auth/v1/authorization/userinfo", now).await;
        match (league, riot_client_dir()) {
            (Ok(info), _) => Ok(info),
            (Err(_), Some(dir)) => self.user_info(&[dir], "/rso-auth/v1/authorization/userinfo", now).await,
            (Err(e), None) => Err(e),
        }
    }

    /// Данные входа из локального API, чей lockfile лежит в одной из папок `dirs`.
    /// В ответе есть личные данные — его нельзя ни сохранять, ни писать в лог.
    async fn user_info(&self, dirs: &[PathBuf], path: &str, now: i64) -> AppResult<LoginInfo> {
        let lock = Lockfile::find(dirs).await?.ok_or(AppError::LcuNotRunning)?;
        let url = format!("https://127.0.0.1:{}{path}", lock.port);
        let response = self.get(&url, lock.password(), LCU_TIMEOUT).await?;
        if !response.status().is_success() {
            return Err(AppError::LcuNotLoggedIn);
        }
        let answer: LcuUserInfo = response.json().await?;
        ban::parse_user_info(&answer.user_info, now).ok_or(AppError::LcuNotReady)
    }

    /// Поиск игрока по Riot ID (на сервере клиента).
    pub async fn summoner_by_riot_id(&self, id: &RiotId) -> AppResult<LcuSummoner> {
        // Параметр запроса кодируем сами: «Имя#TAG» → «%D0%98%D0%BC%D1%8F%23TAG».
        let path = format!("/lol-summoner/v1/summoners?name={}", encode_segment(&id.to_string()));
        self.get_json(&path).await?.ok_or(AppError::AccountNotFound)
    }

    /// Поиск по PUUID клиента — находит игрока, даже если он сменил Riot ID.
    pub async fn summoner_by_puuid(&self, puuid: &str) -> AppResult<LcuSummoner> {
        let path = format!("/lol-summoner/v2/summoners/puuid/{}", encode_segment(puuid));
        self.get_json(&path).await?.ok_or(AppError::AccountNotFound)
    }

    /// Ранги игрока. Поражения клиент отдаёт только для аккаунта, в который в нём выполнен
    /// вход, — у остальных там всегда 0. Чтобы не показывать ложные «100% побед», у чужих
    /// аккаунтов помечаем поражения как неизвестные (`losses: None`).
    pub async fn ranked_by_puuid(&self, puuid: &str) -> AppResult<RankedQueues> {
        let is_current = self.current_summoner().await.is_ok_and(|me| me.puuid == puuid);
        self.ranked_of(puuid, is_current).await
    }

    /// То же, когда уже известно, вошли ли в клиент именно в этот аккаунт (`is_current`):
    /// на один запрос меньше.
    pub async fn ranked_of(&self, puuid: &str, is_current: bool) -> AppResult<RankedQueues> {
        let path = format!("/lol-ranked/v1/ranked-stats/{}", encode_segment(puuid));
        let stats: Option<LcuRankedStats> = self.get_json(&path).await?;
        let mut ranked = stats.map(|s| s.to_queues()).unwrap_or_default();
        if !is_current {
            ranked.hide_losses();
        }
        Ok(ranked)
    }

    /// Последние [`FETCH_MATCHES`] игр игрока (новые первыми). Клиент отдаёт историю
    /// и других игроков своего сервера, не только того, в кого выполнен вход.
    pub async fn recent_matches(&self, puuid: &str) -> AppResult<Vec<MatchSummary>> {
        Ok(self.history(puuid, FETCH_MATCHES, LCU_TIMEOUT).await?.to_summaries())
    }

    /// Последние `count` игр одним запросом.
    ///
    /// Клиент минут пять помнит ответ вместе с тем, сколько игр в нём просили: короткий запрос
    /// обрезал бы историю и в самом клиенте. Поэтому меньше [`FETCH_MATCHES`] не просим.
    async fn history(&self, puuid: &str, count: usize, timeout: Duration) -> AppResult<LcuMatchHistory> {
        let path = format!(
            "/lol-match-history/v1/products/lol/{}/matches?begIndex=0&endIndex={}",
            encode_segment(puuid),
            count - 1 // endIndex включительно
        );
        Ok(self.get_json_within(&path, timeout).await?.unwrap_or_default())
    }

    /// Игры Clash из истории клиента: среди последних [`LCU_LONG_HISTORY`] игр — только
    /// очереди Clash, новые первыми. Проверено 2026-11-22: у ЧУЖИХ игроков клиент отдаёт
    /// историю с опозданием и неполную (сегодняшних игр Clash в ней не было), а 100 игр
    /// грузятся ~10 с — поэтому это запасной путь, когда нет ключа Riot API.
    pub async fn clash_matches(&self, puuid: &str) -> AppResult<Vec<MatchSummary>> {
        let mut games = self.history(puuid, LCU_LONG_HISTORY, LCU_LONG_TIMEOUT).await?.all_summaries();
        games.retain(|g| crate::clash::CLASH_QUEUES.contains(&g.queue_id));
        Ok(games)
    }

    /// Одна игра целиком — все десять игроков (окно «Подробности игры»).
    pub async fn match_details(&self, game_id: i64) -> AppResult<LcuGame> {
        self.get_json(&format!("/lol-match-history/v1/games/{game_id}"))
            .await?
            .ok_or(AppError::MatchNotFound)
    }

    /// Новый аккаунт: Riot ID → профиль, ранги и последние игры.
    /// `region` — сервер аккаунта; вызывающий код проверяет, что он совпадает с сервером клиента.
    /// `old_level` — уровень аккаунта при прошлом обновлении, если оно было давно (см.
    /// [`Self::games_since`]).
    pub async fn fetch_by_riot_id(
        &self,
        id: &RiotId,
        region: Region,
        old_level: Option<i64>,
    ) -> AppResult<AccountSnapshot> {
        let summoner = self.summoner_by_riot_id(id).await?;
        self.snapshot(summoner, id, region, old_level).await
    }

    /// Известный аккаунт по PUUID клиента.
    pub async fn fetch_by_puuid(
        &self,
        puuid: &str,
        current_id: &RiotId,
        region: Region,
        old_level: Option<i64>,
    ) -> AppResult<AccountSnapshot> {
        let summoner = self.summoner_by_puuid(puuid).await?;
        self.snapshot(summoner, current_id, region, old_level).await
    }

    /// Игры для обновления аккаунта. Уровень с давнего обновления вырос — игр могло набраться
    /// больше двадцати: берём с запасом, чтобы в архиве не осталось дыры.
    async fn games_since(&self, summoner: &LcuSummoner, old_level: Option<i64>) -> AppResult<Vec<MatchSummary>> {
        if old_level.is_some_and(|level| summoner.summoner_level > level) {
            match self.history(&summoner.puuid, LCU_LONG_HISTORY, LCU_LONG_TIMEOUT).await {
                Ok(history) => return Ok(history.all_summaries()),
                Err(e) => debug!(error = %e, "длинная история игр не загрузилась — берём обычную"),
            }
        }
        self.recent_matches(&summoner.puuid).await
    }

    async fn snapshot(
        &self,
        summoner: LcuSummoner,
        fallback_id: &RiotId,
        region: Region,
        old_level: Option<i64>,
    ) -> AppResult<AccountSnapshot> {
        let ranked = self.ranked_by_puuid(&summoner.puuid).await?;
        // Игры — дополнение к рангам: не загрузились — ранги всё равно сохраним.
        let matches = match self.games_since(&summoner, old_level).await {
            Ok(matches) => Some(matches),
            Err(e) => {
                warn!(error = %e, "последние игры не загрузились (клиент League)");
                None
            }
        };
        let riot_id = if summoner.game_name.is_empty() || summoner.tag_line.is_empty() {
            fallback_id.clone()
        } else {
            RiotId {
                game_name: summoner.game_name,
                tag_line: summoner.tag_line,
            }
        };
        Ok(AccountSnapshot {
            source: DataSource::Lcu,
            puuid: summoner.puuid,
            riot_id,
            region,
            profile_icon_id: summoner.profile_icon_id,
            summoner_level: summoner.summoner_level,
            ranked,
            matches,
            // Подробности из клиента — отдельный запрос на игру; их догружает
            // фоновый поток после сохранения (backend::archive_details).
            details: Vec::new(),
        })
    }

    // ----- Лобби и выбор чемпионов -------------------------------------------

    /// Этап игры: "None", "Lobby", "Matchmaking", "ReadyCheck", "ChampSelect",
    /// "GameStart", "InProgress", "EndOfGame"…
    pub async fn gameflow_phase(&self) -> AppResult<String> {
        self.get_json("/lol-gameflow/v1/gameflow-phase")
            .await?
            .ok_or(AppError::LcuNotReady)
    }

    /// Сколько валюты в кошельке: «lol_blue_essence», «lol_orange_essence», «RP».
    async fn wallet(&self, currency: &str) -> AppResult<i64> {
        let wallet: HashMap<String, i64> = self
            .get_json(&format!("/lol-inventory/v1/wallet/{currency}"))
            .await?
            .unwrap_or_default();
        Ok(wallet.get(currency).copied().unwrap_or(0))
    }

    /// Инвентарь аккаунта, в который выполнен вход: чемпионы и образы (с названиями),
    /// валюта, честь и ограничения. Только чтение — около десяти GET-запросов.
    pub async fn inventory(&self, fetched_at: i64) -> AppResult<Inventory> {
        let champions: Vec<LcuOwnedChampion> = self
            .get_json("/lol-champions/v1/owned-champions-minimal")
            .await?
            .ok_or(AppError::LcuNotReady)?;
        // id от 10 000 — копии чемпионов для особых режимов («Jade_Aatrox» с id 60266 и т.п.,
        // проверено на живом клиенте): их не считаем, иначе каждый чемпион был бы дважды.
        let mut champion_list: Vec<OwnedChampion> = champions
            .iter()
            .filter(|c| c.ownership.owned && c.id > 0 && c.id < 10_000)
            .map(|c| OwnedChampion {
                id: c.id,
                name: c.name.clone(),
            })
            .collect();
        champion_list.sort_by(|a, b| a.name.cmp(&b.name));

        // Образы с названиями — по номеру призывателя. В ответе все образы игры, свои и чужие:
        // пустой список значит, что клиент ещё не собрал его (бывает сразу после входа). Тогда
        // инвентарь не готов: сохранённый в прошлый раз лучше, чем «0 образов».
        let summoner_id = self.current_summoner().await?.summoner_id;
        let skins: Vec<LcuSkinMinimal> = self
            .get_json(&format!("/lol-champions/v1/inventories/{summoner_id}/skins-minimal"))
            .await?
            .filter(|list: &Vec<LcuSkinMinimal>| !list.is_empty())
            .ok_or(AppError::LcuNotReady)?;
        let skin_list: Vec<OwnedSkin> = skins
            .into_iter()
            // Образы копий чемпионов для особых режимов (championId от 10 000) — тоже копии.
            .filter(|s| s.ownership.owned && !s.is_base && s.id > 0 && s.champion_id < 10_000)
            .map(|s| OwnedSkin {
                id: s.id,
                champion_id: s.champion_id,
                name: s.name,
            })
            .collect();

        Ok(Inventory {
            champions: champion_list.len() as u32,
            skins: skin_list.len() as u32,
            blue_essence: self.wallet("lol_blue_essence").await?,
            orange_essence: self.wallet("lol_orange_essence").await?,
            rp: self.wallet("RP").await?,
            fetched_at,
            champion_list,
            skin_list,
            honor_level: self.honor_level().await,
            restrictions: self.restrictions(fetched_at).await,
        })
    }

    /// Уровень чести; `None` — клиент не ответил.
    async fn honor_level(&self) -> Option<i32> {
        let profile: Option<LcuHonorProfile> = self.get_json("/lol-honor-v2/v1/profile").await.ok().flatten();
        profile.map(|p| p.honor_level)
    }

    /// Ограничения аккаунта, которые действуют сейчас (`now`). Когда ограничения нет, клиент
    /// отвечает 404, нулями или прошедшей датой — тогда его нет и в списке. Ошибки не мешают
    /// остальному инвентарю.
    async fn restrictions(&self, now: i64) -> Vec<Restriction> {
        let mut list = Vec::new();
        let chat: Option<LcuChatRestriction> =
            self.get_json("/lol-player-behavior/v1/chat-restriction").await.ok().flatten();
        if let Some(chat) = chat {
            let games_left = chat.games_remaining.max(0);
            let until = (chat.expiration_millis / 1000) as i64;
            if games_left > 0 || until > now {
                list.push(Restriction { kind: RestrictionKind::Chat, games_left, until });
            }
        }
        let ranked: Option<LcuRankedRestriction> =
            self.get_json("/lol-leaver-buster/v1/ranked-restriction").await.ok().flatten();
        if let Some(ranked) = ranked.filter(|r| r.punished_games_remaining > 0) {
            list.push(Restriction {
                kind: RestrictionKind::Ranked,
                games_left: i64::from(ranked.punished_games_remaining),
                until: 0,
            });
        }
        let leaver: Vec<LcuLeaverNotification> = self
            .get_json("/lol-leaver-buster/v1/notifications")
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        if let Some(games) = leaver
            .iter()
            .filter(|n| n.kind == "PunishedGamesRemaining")
            .map(|n| n.punished_games_remaining)
            .max()
            .filter(|g| *g > 0)
        {
            list.push(Restriction {
                kind: RestrictionKind::LowPriority,
                games_left: i64::from(games),
                until: 0,
            });
        }
        list
    }

    /// Карточки наказаний аккаунта, в который вошли (см. penalty.rs); пусто — их нет или
    /// клиент не ответил. Спрашиваем все версии функции: какую из них заполняет Riot,
    /// неизвестно.
    pub async fn penalties(&self, now: i64) -> Vec<Penalty> {
        let mut list = Vec::new();
        for path in ["v3/reform-cards", "v2/reform-card", "v1/reform-card"] {
            let path = format!("/lol-player-behavior/{path}");
            // Когда карточек нет, клиент отвечает 404 или пустотой — это не ошибка.
            if let Ok(Some(answer)) = self.get_json::<serde_json::Value>(&path).await {
                let found = penalty::parse(&answer, now);
                debug!(path, cards = found.len(), "карточки наказаний");
                penalty::merge(&mut list, found);
            }
        }
        list
    }

    /// Расписание турниров Clash на сервере клиента (пусто — турниров нет).
    pub async fn clash_tournaments(&self) -> AppResult<Vec<LcuClashTournament>> {
        Ok(self.get_json("/lol-clash/v1/all-tournaments").await?.unwrap_or_default())
    }

    /// Текущая игра (`None` — игры нет).
    pub async fn gameflow_session(&self) -> AppResult<Option<LcuGameflowSession>> {
        self.get_json("/lol-gameflow/v1/session").await
    }

    /// Выбор чемпионов (`None` — его сейчас нет).
    pub async fn champ_select_session(&self) -> AppResult<Option<LcuChampSelectSession>> {
        self.get_json("/lol-champ-select/v1/session").await
    }

    /// Выбор чемпионов глазами автобана: ходы, время, заклинания (`None` — его сейчас нет).
    pub async fn draft(&self) -> AppResult<Option<LcuDraft>> {
        self.get_json("/lol-champ-select/v1/session").await
    }

    /// Группа: её участники и очередь (`None` — группы нет).
    pub async fn lobby(&self) -> AppResult<Option<LcuLobby>> {
        self.get_json("/lol-lobby/v2/lobby").await
    }

    /// Названия чемпионов по id (на языке клиента).
    pub async fn champion_names(&self) -> AppResult<HashMap<i32, String>> {
        let list: Vec<LcuChampionSummary> = self
            .get_json("/lol-game-data/assets/v1/champion-summary.json")
            .await?
            .unwrap_or_default();
        // id -1 — «нет чемпиона».
        Ok(list.into_iter().filter(|c| c.id > 0).map(|c| (c.id, c.name)).collect())
    }

    /// Участники чатов из Riot Client (в том числе комнаты выбора чемпионов).
    /// Порт и токен — из аргументов LeagueClientUx.exe (см. `riot_client::read_auth`).
    pub async fn chat_participants(&self, auth: &RiotClientAuth) -> AppResult<Vec<ChatParticipant>> {
        let url = format!("https://127.0.0.1:{}/chat/v5/participants", auth.port);
        let response = self.get(&url, auth.token(), LCU_TIMEOUT).await?;
        let status = response.status();
        debug!(status = status.as_u16(), "Riot Client: участники чата");
        match status {
            s if s.is_success() => Ok(response.json::<ChatParticipants>().await?.participants),
            // Токен устарел (клиент перезапустили) — вызывающий код прочитает его заново.
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(AppError::LcuNotReady),
            // «not connected to chat» — чат ещё подключается.
            s if s.is_server_error() => Err(AppError::ChatUnavailable),
            s => Err(AppError::UnexpectedStatus(s.as_u16())),
        }
    }

    // ----- Clash (только чтение) ------------------------------------------------

    /// Турниры Clash, в которых зарегистрирован аккаунт из клиента (пусто — ни в одном).
    pub async fn clash_summary(&self) -> AppResult<Vec<LcuClashSummary>> {
        Ok(self.get_json("/lol-clash/v1/tournament-summary").await?.unwrap_or_default())
    }

    /// Сетка турнира (`None` — её ещё нет).
    pub async fn clash_bracket(&self, bracket_id: i64) -> AppResult<Option<LcuClashBracket>> {
        self.get_json(&format!("/lol-clash/v1/bracket/{bracket_id}")).await
    }

    /// Состав команды. Клиент отдаёт свою команду и любую команду из вашей сетки.
    pub async fn clash_roster(&self, roster_id: i64) -> AppResult<Option<LcuClashRoster>> {
        self.get_json(&format!("/lol-clash/v1/roster/{roster_id}")).await
    }

    /// Игрок по summonerId (в Clash участники команд даны именно так).
    pub async fn summoner_by_id(&self, summoner_id: u64) -> AppResult<LcuSummonerById> {
        self.get_json(&format!("/lol-summoner/v1/summoners/{summoner_id}"))
            .await?
            .ok_or(AppError::AccountNotFound)
    }

    /// Итоги команды Clash в турнире: кто на ком играл в каждом раунде (`None` — команды нет).
    pub async fn clash_roster_stats(&self, roster_id: i64) -> AppResult<Option<LcuClashRosterStats>> {
        self.get_json(&format!("/lol-clash/v1/roster/{roster_id}/stats")).await
    }

    /// Основные линии каждого чемпиона, как их рекомендует клиент (для рун):
    /// id чемпиона строкой → позиции по порядку. Проверено на живом клиенте (RU, 2026-11-22).
    pub async fn champion_positions(&self) -> AppResult<HashMap<String, LcuRecommendedPositions>> {
        Ok(self
            .get_json("/lol-perks/v1/recommended-champion-positions")
            .await?
            .unwrap_or_default())
    }

    /// Основная линия чемпиона ("TOP" … "UTILITY"): с позицией NONE клиент отдаёт
    /// рекомендуемые руны для основной линии, она и записана в странице.
    /// Проверено на живом клиенте (RU, 2026-11-22): Darius → TOP, Swain → UTILITY.
    /// `None` — клиент не знает чемпиона.
    pub async fn champion_main_position(&self, champion_id: i32) -> AppResult<Option<String>> {
        let path = format!("/lol-perks/v1/recommended-pages/champion/{champion_id}/position/NONE/map/11");
        let pages: Vec<LcuRecommendedPage> = self.get_json(&path).await?.unwrap_or_default();
        let main = pages.iter().find(|p| p.is_default_position).or(pages.first());
        Ok(main.map(|p| p.position.clone()).filter(|p| !p.is_empty()))
    }

    /// Данные вкладки «Разведка»: мастерство и чемпионы сезона.
    /// Параметр — JSON-массив PUUID: `puuids=["…","…"]`.
    pub async fn clash_scouting(&self, puuids: &[String]) -> AppResult<Vec<LcuScoutingChampions>> {
        if puuids.is_empty() {
            return Ok(Vec::new());
        }
        let list = serde_json::to_string(puuids).unwrap_or_default();
        let path = format!("/lol-clash/v1/scouting/champions?puuids={}", encode_segment(&list));
        Ok(self.get_json(&path).await?.unwrap_or_default())
    }

    // ----- HTTP ---------------------------------------------------------------

    /// GET на 127.0.0.1 с Basic-авторизацией `riot:<токен>`.
    async fn get(&self, url: &str, token: &str, timeout: Duration) -> AppResult<reqwest::Response> {
        self.http
            .get(url)
            .timeout(timeout)
            // basic_auth сам помечает заголовок как секретный (не попадёт в отладочный вывод).
            .basic_auth("riot", Some(token))
            .header(ACCEPT, "application/json")
            .send()
            .await
            .map_err(lcu_error)
    }

    /// GET к LCU. `Ok(None)` на 404.
    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> AppResult<Option<T>> {
        self.get_json_within(path, LCU_TIMEOUT).await
    }

    /// То же со своим пределом ожидания — для ответов, которые клиент собирает долго.
    async fn get_json_within<T: DeserializeOwned>(&self, path: &str, timeout: Duration) -> AppResult<Option<T>> {
        // lockfile читаем каждый раз: после перезапуска клиента порт и пароль новые.
        // Замок на список папок держим только на время копирования указателя —
        // через `.await` его держать нельзя (другие задачи ждали бы).
        let dirs = self.current_dirs();
        let lock = Lockfile::find(&dirs)
            .await?
            .ok_or(AppError::LcuNotRunning)?;
        let url = format!("https://127.0.0.1:{}{path}", lock.port);
        let response = self.get(&url, lock.password(), timeout).await?;

        let status = response.status();
        debug!(path, status = status.as_u16(), "LCU");
        match status {
            s if s.is_success() => Ok(Some(response.json::<T>().await?)),
            StatusCode::NOT_FOUND => Ok(None),
            // Остался lockfile от прошлого запуска (клиент упал) — пароль уже не тот.
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(AppError::LcuNotRunning),
            // Клиент запущен, но нужная его часть ещё не загрузилась.
            s if s.is_server_error() => Err(AppError::LcuNotReady),
            s => Err(AppError::UnexpectedStatus(s.as_u16())),
        }
    }

    /// Поставить образ (skin) фоном профиля. Фон меняется у того аккаунта, в который
    /// сейчас выполнен вход в клиенте League, — так устроен сам LCU.
    ///
    /// `skin_id` — id образа из каталога CommunityDragon (см. [`crate::wallpapers`]).
    pub async fn set_background_skin(&self, skin_id: i64) -> AppResult<()> {
        let body = json!({ "key": "backgroundSkinId", "value": skin_id });
        let found = self
            .send(Method::POST, "/lol-summoner/v1/current-summoner/summoner-profile", Some(&body))
            .await?;
        debug!(skin_id, found, "LCU: смена фона профиля");
        // 404 — профиль ещё не готов, обычно вход не выполнен.
        if found { Ok(()) } else { Err(AppError::LcuNotLoggedIn) }
    }

    /// Нажать «Принять» в окне «Игра найдена». `Ok(true)` — приняли; `Ok(false)` — нечего
    /// принимать: окна уже нет или игрок сам ответил (в том числе «Отклонить» — его
    /// решение не трогаем).
    pub async fn accept_ready_check(&self) -> AppResult<bool> {
        let Some(check) = self.get_json::<ReadyCheck>("/lol-matchmaking/v1/ready-check").await? else {
            return Ok(false);
        };
        if !check.needs_answer() {
            return Ok(false);
        }
        self.send(Method::POST, "/lol-matchmaking/v1/ready-check/accept", None).await
    }

    /// Поставить чемпиона на место вашего бана, а с `confirm` — и подтвердить бан. `action_id` —
    /// номер хода из [`Self::draft`]. `Ok(false)` — такого хода уже нет.
    pub async fn ban_champion(&self, action_id: i64, champion_id: i32, confirm: bool) -> AppResult<bool> {
        let body = json!({ "type": "ban", "championId": champion_id, "completed": confirm });
        self.send(Method::PATCH, &format!("/lol-champ-select/v1/session/actions/{action_id}"), Some(&body)).await
    }

    /// Поставить заклинания на клавиши D и F. `Ok(false)` — выбора чемпионов уже нет.
    pub async fn set_spells(&self, d: u64, f: u64) -> AppResult<bool> {
        let body = json!({ "spell1Id": d, "spell2Id": f });
        self.send(Method::PATCH, "/lol-champ-select/v1/session/my-selection", Some(&body)).await
    }

    /// Запрос к LCU, который что-то меняет (POST или PATCH). `Ok(false)` на 404.
    async fn send(&self, method: Method, path: &str, body: Option<&serde_json::Value>) -> AppResult<bool> {
        // lockfile League (не Riot Client) — порт и пароль, как в get_json.
        let dirs = self.current_dirs();
        let lock = Lockfile::find(&dirs).await?.ok_or(AppError::LcuNotRunning)?;
        let url = format!("https://127.0.0.1:{}{path}", lock.port);
        let mut request = self
            .http
            .request(method.clone(), &url)
            // basic_auth сам помечает заголовок секретным (пароль не попадёт в лог).
            .basic_auth("riot", Some(lock.password()))
            .header(ACCEPT, "application/json");
        if let Some(body) = body {
            request = request.json(body);
        }
        let status = request.send().await.map_err(lcu_error)?.status();
        debug!(%method, path, status = status.as_u16(), "LCU: изменение");
        match status {
            s if s.is_success() => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            // Остался lockfile от прошлого запуска (клиент упал) — пароль уже не тот.
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(AppError::LcuNotRunning),
            s if s.is_server_error() => Err(AppError::LcuNotReady),
            s => Err(AppError::UnexpectedStatus(s.as_u16())),
        }
    }
}

/// Ответ `userinfo`: внутри — JWT или JSON, разбирает его ban.rs. Без `Debug`: там личные данные.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LcuUserInfo {
    user_info: String,
}

/// Ответ `/lol-matchmaking/v1/ready-check` — окно «Игра найдена».
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ReadyCheck {
    /// «InProgress», пока окно открыто; «Invalid», если его нет.
    state: String,
    /// Ответ игрока: «None» — ещё не ответил, «Accepted», «Declined».
    player_response: String,
}

impl ReadyCheck {
    /// Окно открыто, а игрок ещё не нажал ни «Принять», ни «Отклонить».
    fn needs_answer(&self) -> bool {
        self.state == "InProgress" && self.player_response == "None"
    }
}

/// Ошибки соединения с LCU переводим в понятные состояния клиента.
fn lcu_error(e: reqwest::Error) -> AppError {
    if e.is_connect() {
        AppError::LcuNotRunning // lockfile есть, а порт закрыт: клиент только что закрылся
    } else if e.is_timeout() {
        AppError::LcuNotReady
    } else {
        AppError::from(e)
    }
}

#[cfg(test)]
mod ready_check_tests {
    use super::ReadyCheck;

    fn parse(json: &str) -> ReadyCheck {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn accepts_only_unanswered_open_check() {
        assert!(parse(r#"{"state":"InProgress","playerResponse":"None","timer":3.0}"#).needs_answer());
        // Сам нажал «Отклонить» или уже принял — не трогаем.
        assert!(!parse(r#"{"state":"InProgress","playerResponse":"Declined"}"#).needs_answer());
        assert!(!parse(r#"{"state":"InProgress","playerResponse":"Accepted"}"#).needs_answer());
        // Окна нет.
        assert!(!parse(r#"{"state":"Invalid","playerResponse":"None"}"#).needs_answer());
        assert!(!parse("{}").needs_answer());
    }
}
