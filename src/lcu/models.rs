//! Ответы LCU (только нужные нам поля; остальные serde пропускает).

use std::collections::HashMap;
use std::time::Duration;

use serde::Deserialize;

use crate::lobby;
use crate::riot::models::{
    ArenaPlayer, FETCH_MATCHES, LeagueEntryDto, MATCH_DETAILS_VERSION, MATCH_STATS_VERSION, arena_teams, has_lanes, is_arena,
    role_by_place, role_item,
};
use crate::riot::{MatchDetails, MatchSummary, PlayerLine, PlayerStats, RankedQueues, TeamDetails, Tier};

/// `/lol-summoner/v1/current-summoner`, `/lol-summoner/v1/summoners?name=...`,
/// `/lol-summoner/v2/summoners/puuid/{puuid}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LcuSummoner {
    /// Настоящий PUUID (UUID). У Riot API он другой — зашифрованный.
    pub puuid: String,
    #[serde(default)]
    pub game_name: String,
    #[serde(default)]
    pub tag_line: String,
    pub profile_icon_id: i32,
    pub summoner_level: i64,
    /// Номер призывателя на сервере (нужен для запросов коллекции).
    #[serde(default)]
    pub summoner_id: u64,
}

/// `/riotclient/region-locale`.
#[derive(Debug, Clone, Deserialize)]
pub struct LcuRegionLocale {
    pub region: String,
}

/// `/lol-champ-select/v1/session` — выбор чемпионов (404, если его сейчас нет).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuChampSelectSession {
    /// Очередь: 420 — соло/дуо, 440 — флекс.
    pub queue_id: Option<i32>,
    pub local_player_cell_id: i64,
    pub my_team: Vec<LcuChampSelectMember>,
}

/// Игрок своей команды в выборе чемпионов. В ранговых у чужих игроков
/// `puuid`, `game_name` и `tag_line` пустые — клиент их скрывает.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuChampSelectMember {
    pub cell_id: i64,
    /// "top", "jungle", "middle", "bottom", "utility" или "" (без позиций).
    pub assigned_position: String,
    pub champion_id: i32,
    /// Чемпион, которого игрок собирается взять (ещё не выбран окончательно).
    pub champion_pick_intent: i32,
    pub puuid: String,
    pub game_name: String,
    pub tag_line: String,
}

/// Тот же выбор чемпионов, но с ходами, временем и заклинаниями — для автобана (см. draft.rs).
/// Отдельно от [`LcuChampSelectSession`]: если клиент однажды что-то здесь поменяет, имена и
/// линии на вкладке «Лобби» от этого не пропадут.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuDraft {
    pub queue_id: Option<i32>,
    pub local_player_cell_id: i64,
    pub my_team: Vec<LcuDraftMember>,
    pub their_team: Vec<LcuDraftMember>,
    /// Ходы по порядку; внутри группы — одновременные (в ранговой банят все сразу).
    pub actions: Vec<Vec<LcuDraftAction>>,
    pub bans: LcuDraftBans,
    pub timer: LcuDraftTimer,
}

impl LcuDraft {
    /// Вы сами.
    pub fn me(&self) -> Option<&LcuDraftMember> {
        self.my_team.iter().find(|m| m.cell_id == self.local_player_cell_id)
    }

    /// Ваши ходы: баны и выбор чемпиона.
    pub fn own_actions(&self) -> impl Iterator<Item = &LcuDraftAction> {
        self.actions.iter().flatten().filter(|a| a.actor_cell_id == self.local_player_cell_id)
    }

    /// Этот ход уже позади: началось то, что идёт после него.
    pub fn is_past(&self, action_id: i64) -> bool {
        let later = self.actions.iter().skip_while(|group| group.iter().all(|a| a.id != action_id)).skip(1);
        later.flatten().any(|a| a.completed || a.is_in_progress)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuDraftMember {
    pub cell_id: i64,
    pub assigned_position: String,
    pub champion_id: i32,
    /// Кого игрок показывает: «хочу взять его».
    pub champion_pick_intent: i32,
    /// Заклинание на D.
    pub spell1_id: u64,
    /// Заклинание на F.
    pub spell2_id: u64,
}

/// Ход в выборе чемпионов.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuDraftAction {
    pub id: i64,
    pub actor_cell_id: i64,
    /// Кто стоит на месте хода: 0 — никто, −1 — «никого не банить».
    pub champion_id: i32,
    /// "ban", "pick" или служебный "ten_bans_reveal".
    #[serde(rename = "type")]
    pub kind: String,
    pub completed: bool,
    pub is_in_progress: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuDraftBans {
    pub my_team_bans: Vec<i32>,
    pub their_team_bans: Vec<i32>,
}

/// Время этапа, мс.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuDraftTimer {
    /// "PLANNING" — показывают, кого хотят взять; "BAN_PICK" — баны и выбор; "FINALIZATION",
    /// "GAME_STARTING" — всё решено.
    pub phase: String,
    pub adjusted_time_left_in_phase: f64,
    pub total_time_in_phase: f64,
    /// Когда клиент назвал этот остаток (мс от 1970 года, по часам этого компьютера).
    pub internal_now_in_epoch_ms: f64,
    pub is_infinite: bool,
}

impl LcuDraftTimer {
    /// Сколько осталось до конца этапа. Между изменениями клиент отдаёт один и тот же остаток,
    /// поэтому вычитаем, сколько прошло с тех пор. `None` — время не ограничено или неизвестно:
    /// если прошло больше, чем длится весь этап, значит, часы клиента и наши разошлись.
    pub fn left(&self, unix_ms: f64) -> Option<Duration> {
        let age = (unix_ms - self.internal_now_in_epoch_ms).max(0.0);
        if self.is_infinite || self.total_time_in_phase <= 0.0 || age > self.total_time_in_phase {
            return None;
        }
        let left = (self.adjusted_time_left_in_phase - age).clamp(0.0, self.total_time_in_phase);
        Some(Duration::from_millis(left as u64))
    }
}

/// `/lol-champions/v1/owned-champions-minimal` — чемпионы аккаунта из клиента (там же —
/// бесплатные на этой неделе).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LcuOwnedChampion {
    pub id: i32,
    /// На языке клиента.
    pub name: String,
    pub ownership: LcuOwnership,
}

/// `/lol-champions/v1/inventories/{summonerId}/skins-minimal` — все образы игры
/// с пометкой, какие есть на аккаунте.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuSkinMinimal {
    pub id: i32,
    pub champion_id: i32,
    /// На языке клиента: «Звёздная защитница Ари».
    pub name: String,
    /// Базовый образ есть у всех, у кого есть чемпион, — его не считаем.
    pub is_base: bool,
    pub ownership: LcuOwnership,
}

/// `/lol-honor-v2/v1/profile`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuHonorProfile {
    pub honor_level: i32,
}

/// `/lol-player-behavior/v1/chat-restriction` (404 — ограничения нет).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuChatRestriction {
    pub games_remaining: i64,
    /// Миллисекунды unix; 0 — по времени не ограничено.
    pub expiration_millis: u64,
}

/// `/lol-leaver-buster/v1/ranked-restriction`.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuRankedRestriction {
    pub punished_games_remaining: i32,
}

/// `/lol-leaver-buster/v1/notifications` — штрафы за выходы из игр.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuLeaverNotification {
    /// "PunishedGamesRemaining" (очередь с задержкой), "OnLockoutWarning" и др.
    #[serde(rename = "type")]
    pub kind: String,
    pub punished_games_remaining: i32,
}

/// `/lol-clash/v1/all-tournaments` — расписание турниров Clash.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuClashTournament {
    pub id: i64,
    /// Ключ перевода названия, например «tournament_name_bilgewater».
    pub name_loc_key: String,
    pub name_loc_key_secondary: String,
    /// Миллисекунды unix.
    pub schedule_time: i64,
    pub schedule_end_time: i64,
    /// До какого момента можно собрать команду (мс unix).
    pub roster_create_deadline: i64,
    /// "CANCELLED", "DEFAULT", "PAUSED", "PRERESUME".
    pub status: String,
    pub phases: Vec<LcuClashTournamentPhase>,
}

/// День турнира: когда открывается регистрация и когда начинаются игры.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuClashTournamentPhase {
    pub id: i64,
    /// Миллисекунды unix.
    pub registration_time: i64,
    pub start_time: i64,
    pub cancelled: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LcuOwnership {
    pub owned: bool,
}

/// `/lol-gameflow/v1/session` — текущая игра: номер, очередь, кто на ком и на какой позиции.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuGameflowSession {
    pub game_data: LcuGameData,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuGameData {
    pub game_id: i64,
    pub queue: LcuGameQueue,
    pub player_champion_selections: Vec<LcuChampionSelection>,
    pub team_one: Vec<LcuGameMember>,
    pub team_two: Vec<LcuGameMember>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LcuGameQueue {
    pub id: i32,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuChampionSelection {
    pub champion_id: i32,
    pub puuid: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuGameMember {
    pub puuid: String,
    /// «TOP», «JUNGLE», «MIDDLE», «BOTTOM», «UTILITY» или «NONE».
    pub selected_position: String,
}

/// `/lol-lobby/v2/lobby` — группа до начала поиска игры.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuLobby {
    pub game_config: Option<LcuLobbyConfig>,
    pub members: Vec<LcuLobbyMember>,
}

/// Во что собирается играть группа.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuLobbyConfig {
    pub queue_id: Option<i32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LcuLobbyMember {
    pub puuid: String,
}

/// `/lol-game-data/assets/v1/champion-summary.json` — id и название чемпиона.
#[derive(Debug, Deserialize)]
pub struct LcuChampionSummary {
    pub id: i32,
    pub name: String,
}

/// Riot Client `/chat/v5/participants` — участники всех чатов, где вы сейчас есть.
/// Поля в snake_case (так отвечает Riot Client).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ChatParticipants {
    pub participants: Vec<ChatParticipant>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ChatParticipant {
    /// Идентификатор комнаты чата; у выбора чемпионов в нём есть «champ-select».
    pub cid: String,
    pub game_name: String,
    pub game_tag: String,
    pub puuid: String,
}

/// `/lol-match-history/v1/products/lol/{puuid}/matches?begIndex=0&endIndex=19` —
/// последние игры игрока, новые первыми (`endIndex` включительно: 0..=19 — двадцать игр).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LcuMatchHistory {
    pub games: LcuGameList,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LcuGameList {
    pub games: Vec<LcuGame>,
}

/// Одна игра. В списке последних игр в `participants` — только сам игрок,
/// а `/lol-match-history/v1/games/{gameId}` отдаёт всех десятерых.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuGame {
    pub game_id: i64,
    /// «EUW1», «RU» — как в id игр Riot API («EUW1_7012345678»).
    pub platform_id: String,
    /// Начало игры, unix-время в миллисекундах.
    pub game_creation: i64,
    /// Длительность в секундах.
    pub game_duration: i64,
    pub queue_id: i32,
    pub participants: Vec<LcuParticipant>,
    /// Имена игроков: связаны с `participants` через `participant_id`.
    pub participant_identities: Vec<LcuParticipantIdentity>,
    pub teams: Vec<LcuTeam>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuParticipant {
    pub participant_id: i32,
    /// 100 — синяя команда, 200 — красная.
    pub team_id: i32,
    pub champion_id: i32,
    pub stats: LcuParticipantStats,
    pub timeline: LcuTimeline,
}

/// Линия и роль игрока, как их определил сервер по ходу игры.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuTimeline {
    /// «TOP», «JUNGLE», «MIDDLE», «BOTTOM» или «NONE».
    pub lane: String,
    /// «SOLO», «CARRY», «SUPPORT», «DUO_CARRY», «DUO_SUPPORT», «NONE»…
    pub role: String,
}

impl LcuTimeline {
    /// Позиция в нашем виде («top» … «utility»); пусто — клиент её не знает.
    /// Клиент часто отдаёт «NONE» вместо линии (и тогда роль у всех одинаковая,
    /// ей верить нельзя), поэтому позицию берём, только когда линия названа.
    ///
    /// Это лишь догадка клиента, и часто неверная. Где роли раздаёт подбор игроков, берём их
    /// по местам в команде (см. [`role_by_place`]).
    pub fn position(&self) -> String {
        match (self.lane.as_str(), self.role.as_str()) {
            ("TOP", _) => "top",
            ("JUNGLE", _) => "jungle",
            ("MIDDLE" | "MID", _) => "middle",
            ("BOTTOM", "SUPPORT" | "DUO_SUPPORT") => "utility",
            ("BOTTOM", "CARRY" | "DUO_CARRY") => "bottom",
            _ => "",
        }
        .to_string()
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuParticipantStats {
    pub champ_level: u32,
    pub kills: u32,
    pub deaths: u32,
    pub assists: u32,
    pub total_minions_killed: u32,
    pub neutral_minions_killed: u32,
    pub gold_earned: u32,
    pub total_damage_dealt_to_champions: u32,
    pub vision_score: u32,
    pub largest_multi_kill: u32,
    pub item0: i32,
    pub item1: i32,
    pub item2: i32,
    pub item3: i32,
    pub item4: i32,
    pub item5: i32,
    pub item6: i32,
    /// Ячейка роли (см. [`role_item`]).
    pub role_bound_item: i32,
    pub win: bool,
    /// Арена: номер маленькой команды и её место. В других режимах — 0.
    pub player_subteam_id: i32,
    pub subteam_placement: i32,
    /// Ремейк: игру закончили в первые минуты.
    pub game_ended_in_early_surrender: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuParticipantIdentity {
    pub participant_id: i32,
    pub player: LcuPlayer,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuPlayer {
    pub puuid: String,
    pub game_name: String,
    pub tag_line: String,
}

/// Итоги команды. Поле `win` клиент отдаёт строкой («Win» / «Fail») — его не разбираем,
/// победу берём из показателей игроков.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuTeam {
    pub team_id: i32,
    pub tower_kills: u32,
    pub dragon_kills: u32,
    pub baron_kills: u32,
}

impl LcuParticipant {
    /// Место в команде (с нуля) по номеру в игре: у синих номера 1–5, у красных 6–10.
    fn place(&self) -> Option<usize> {
        usize::try_from(self.participant_id - 1).ok().filter(|index| *index < 10).map(|index| index % 5)
    }

    fn to_stats(&self, queue_id: i32) -> PlayerStats {
        let s = &self.stats;
        PlayerStats {
            champion_id: self.champion_id,
            champion: String::new(),
            champ_level: s.champ_level,
            kills: s.kills,
            deaths: s.deaths,
            assists: s.assists,
            cs: s.total_minions_killed + s.neutral_minions_killed,
            gold: s.gold_earned,
            damage: s.total_damage_dealt_to_champions,
            vision: s.vision_score,
            items: vec![s.item0, s.item1, s.item2, s.item3, s.item4, s.item5, s.item6],
            role_item: role_item(s.role_bound_item),
            largest_multi_kill: s.largest_multi_kill,
            position: if has_lanes(queue_id) { self.timeline.position() } else { String::new() },
        }
    }
}

impl LcuGame {
    fn match_id(&self) -> String {
        format!("{}_{}", self.platform_id, self.game_id)
    }

    fn duration_secs(&self) -> u32 {
        self.game_duration.max(0) as u32
    }

    /// Обе команды целиком. `me_puuid` — PUUID клиента League (чью строку выделить).
    pub fn details(&self, me_puuid: Option<&str>) -> MatchDetails {
        let player = |p: &LcuParticipant| {
            let identity = self
                .participant_identities
                .iter()
                .find(|i| i.participant_id == p.participant_id)
                .map(|i| &i.player);
            PlayerLine {
                riot_id: identity.and_then(|i| lobby::riot_id(&i.game_name, &i.tag_line)),
                is_me: identity.is_some_and(|i| me_puuid == Some(i.puuid.as_str())),
                stats: p.to_stats(self.queue_id),
            }
        };
        let mut teams: Vec<TeamDetails> = [100, 200]
            .into_iter()
            .map(|team_id| {
                let members: Vec<&LcuParticipant> = self.participants.iter().filter(|p| p.team_id == team_id).collect();
                let team = self.teams.iter().find(|t| t.team_id == team_id);
                TeamDetails {
                    win: members.iter().any(|p| p.stats.win),
                    towers: team.map_or(0, |t| t.tower_kills),
                    dragons: team.map_or(0, |t| t.dragon_kills),
                    barons: team.map_or(0, |t| t.baron_kills),
                    players: members.into_iter().map(player).collect(),
                }
            })
            .filter(|t| !t.players.is_empty())
            .collect();
        // В Арене 100 и 200 — не команды, а верхняя и нижняя половина итоговой таблицы.
        if is_arena(self.queue_id) {
            let small = arena_teams(
                self.participants
                    .iter()
                    .map(|p| ArenaPlayer {
                        team: p.stats.player_subteam_id,
                        place: p.stats.subteam_placement,
                        win: p.stats.win,
                        line: player(p),
                    })
                    .collect(),
            );
            if !small.is_empty() {
                teams = small;
            }
        }
        // Режимы, где команды не 100/200, — всех одним списком.
        if teams.is_empty() && !self.participants.is_empty() {
            teams.push(TeamDetails {
                win: false,
                towers: 0,
                dragons: 0,
                barons: 0,
                players: self.participants.iter().map(player).collect(),
            });
        }
        let mut details = MatchDetails {
            id: self.match_id(),
            queue_id: self.queue_id,
            played_at: self.game_creation / 1000,
            duration_secs: self.duration_secs(),
            remake: self.participants.iter().any(|p| p.stats.game_ended_in_early_surrender),
            version: MATCH_DETAILS_VERSION,
            teams,
        };
        details.trust_places();
        details.put_my_team_first();
        details
    }
}

impl LcuMatchHistory {
    /// В общий формат. Новые игры первыми, не больше `FETCH_MATCHES`.
    pub fn to_summaries(&self) -> Vec<MatchSummary> {
        let mut matches = self.all_summaries();
        matches.truncate(FETCH_MATCHES);
        matches
    }

    /// Все игры ответа, новые первыми.
    pub fn all_summaries(&self) -> Vec<MatchSummary> {
        let games = &self.games.games;
        // В списке только сам игрок, но под тем же номером, что и в самой игре. Если номер у
        // всех игр «1», клиент их не проставил, и о месте в команде они ничего не говорят.
        let numbered = games.iter().filter_map(|g| g.participants.first()).any(|p| p.participant_id > 1);
        let mut matches: Vec<MatchSummary> = games
            .iter()
            .filter_map(|g| {
                let me = g.participants.first()?;
                let mut stats = me.to_stats(g.queue_id);
                if let Some(role) = me.place().filter(|_| numbered).and_then(|place| role_by_place(g.queue_id, place)) {
                    stats.position = role.to_string();
                }
                Some(MatchSummary {
                    id: g.match_id(),
                    win: me.stats.win,
                    remake: me.stats.game_ended_in_early_surrender,
                    queue_id: g.queue_id,
                    played_at: g.game_creation / 1000,
                    duration_secs: g.duration_secs(),
                    stats_version: MATCH_STATS_VERSION,
                    me: stats,
                })
            })
            .collect();
        // Клиент и так отдаёт новые первыми, но порядок не обещан — сортируем сами.
        matches.sort_by_key(|m| std::cmp::Reverse(m.played_at));
        matches
    }
}

/// `/lol-ranked/v1/ranked-stats/{puuid}`: список по всем очередям (включая TFT).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LcuRankedStats {
    pub queues: Vec<LcuQueue>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuQueue {
    pub queue_type: String,
    /// "PLATINUM", "MASTER"... Пустая строка — нет ранга.
    pub tier: String,
    /// "I".."IV". "NA" — нет ранга или тир без дивизионов (Мастер и выше).
    pub division: String,
    pub league_points: i32,
    pub wins: u32,
    pub losses: u32,
}

impl LcuRankedStats {
    /// Переводим в формат Riot API и разбираем общим кодом (`RankedQueues::from_entries`).
    pub fn to_queues(&self) -> RankedQueues {
        let entries: Vec<LeagueEntryDto> = self
            .queues
            .iter()
            .filter_map(|q| {
                let tier = Tier::from_api(&q.tier)?; // нет ранга — пропускаем молча
                // У Мастера и выше в LCU дивизион "NA", а в Riot API — "I".
                let rank = if tier.is_apex() { "I" } else { q.division.as_str() };
                Some(LeagueEntryDto {
                    queue_type: q.queue_type.clone(),
                    tier: q.tier.clone(),
                    rank: rank.to_string(),
                    league_points: q.league_points,
                    wins: q.wins,
                    losses: q.losses,
                })
            })
            .collect();
        RankedQueues::from_entries(&entries)
    }
}

// ----- Clash ------------------------------------------------------------------
// Проверено на живом клиенте (RU, 2026-11-21) во время фазы «Разведка».

/// `/lol-clash/v1/tournament-summary` — турниры, в которых вы зарегистрированы.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuClashSummary {
    /// "UPCOMING", "LOCK_IN", "SCOUTING", "IN_GAME", "RESULTS", "IDLE".
    pub state: String,
    pub tournament_id: i64,
    /// Здесь строкой, в сетке — числом.
    pub roster_id: String,
    /// 0 — сетки ещё нет.
    pub bracket_id: i64,
}

impl LcuClashSummary {
    /// Ваша команда в этом турнире; `None` — вы в нём не участвуете.
    pub fn roster(&self) -> Option<i64> {
        self.roster_id.parse::<i64>().ok().filter(|id| *id > 0)
    }
}

/// `/lol-clash/v1/bracket/{bracketId}` — сетка турнира: все матчи и команды.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuClashBracket {
    pub id: i64,
    pub size: i32,
    pub matches: Vec<LcuBracketMatch>,
    pub rosters: Vec<LcuBracketRoster>,
    pub is_complete: bool,
}

/// Матч сетки. У будущих матчей вместо команд — отрицательные id матчей, из которых
/// придут победитель или проигравший (`-1048662`), или 0.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuBracketMatch {
    pub id: i64,
    pub round: i32,
    pub roster_id1: i64,
    pub roster_id2: i64,
    /// "UPCOMING", "COMPLETED", …
    pub status: String,
    /// 0 — ещё не сыгран.
    pub winner_id: i64,
    pub loser_bracket: bool,
    /// Когда начнётся раунд (мс unix); -1 — неизвестно.
    pub round_start_time: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuBracketRoster {
    pub roster_id: i64,
    pub name: String,
    pub short_name: String,
}

/// `/lol-clash/v1/roster/{rosterId}` — команда (своя или любая из вашей сетки).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuClashRoster {
    pub id: String,
    pub name: String,
    pub short_name: String,
    pub captain_summoner_id: u64,
    pub members: Vec<LcuClashRosterMember>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuClashRosterMember {
    pub summoner_id: u64,
    /// "TOP", "JUNGLE", "MIDDLE", "BOTTOM", "UTILITY", "FILL", "UNSELECTED".
    /// У соперников клиент показывает "FILL", пока те не выбрали позиции.
    pub position: String,
}

/// `/lol-summoner/v1/summoners/{summonerId}` — участники Clash-команд даны по summonerId.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuSummonerById {
    pub summoner_id: u64,
    pub puuid: String,
    pub game_name: String,
    pub tag_line: String,
    pub profile_icon_id: i32,
    pub summoner_level: i64,
}

/// `/lol-clash/v1/scouting/champions?puuids=[…]` — то же, что вкладка «Разведка» в клиенте.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuScoutingChampions {
    /// summonerId.
    pub player_id: u64,
    pub top_masteries: Vec<LcuScoutingMastery>,
    pub top_season_champions: Vec<LcuScoutingSeasonChampion>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuScoutingMastery {
    pub champion_id: i32,
    pub champion_points: i64,
}

/// Линии чемпиона из `/lol-perks/v1/recommended-champion-positions` (ответ — объект
/// «id чемпиона строкой → это»). ВНИМАНИЕ (проверено 2026-11-22): порядок алфавитный,
/// а не по популярности (у Darius «JUNGLE, TOP») — основную линию отсюда не узнать,
/// она в [`LcuRecommendedPage`].
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuRecommendedPositions {
    /// "TOP", "JUNGLE", "MIDDLE", "BOTTOM", "UTILITY".
    pub recommended_positions: Vec<String>,
}

/// Итоги команды Clash в её турнире (`/lol-clash/v1/roster/{rosterId}/stats`; работает и
/// для команды соперника — проверено 2026-11-22). Команда живёт один день турнира, так что
/// здесь — только сегодняшние раунды.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuClashRosterStats {
    pub period_stats: Vec<LcuClashPeriodStats>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuClashPeriodStats {
    /// Начало дня турнира, unix-время в миллисекундах.
    pub time: i64,
    pub match_stats: Vec<LcuClashMatchStats>,
}

/// Один раунд. `game_id` 0 — игры не было (соперник не явился).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuClashMatchStats {
    pub round: i32,
    pub duration_ms: i64,
    pub win: bool,
    pub game_id: i64,
    /// summonerId строкой → id чемпиона; здесь все десять игроков игры.
    pub player_champion_ids: HashMap<String, i32>,
}

/// Рекомендуемая страница рун из
/// `/lol-perks/v1/recommended-pages/champion/{id}/position/NONE/map/11`: с позицией NONE
/// клиент отдаёт страницы для основной линии чемпиона (`isDefaultPosition: true`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuRecommendedPage {
    pub position: String,
    pub is_default_position: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LcuScoutingSeasonChampion {
    pub champion_id: i32,
    pub game_count: u32,
    pub win_count: u32,
    /// Например "3.4".
    pub kda: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Форма ответа взята с настоящего клиента (значения изменены).
    const SAMPLE: &str = r#"{"queues":[
        {"queueType":"RANKED_SOLO_5x5","tier":"PLATINUM","division":"III","leaguePoints":42,
         "wins":20,"losses":18,"isProvisional":false},
        {"queueType":"RANKED_FLEX_SR","tier":"","division":"NA","leaguePoints":0,
         "wins":0,"losses":0,"isProvisional":true},
        {"queueType":"RANKED_TFT","tier":"GOLD","division":"I","leaguePoints":1,
         "wins":1,"losses":1}
    ], "queueMap": {}, "seasons": {}}"#;

    #[test]
    fn converts_lcu_ranked_stats() {
        let stats: LcuRankedStats = serde_json::from_str(SAMPLE).unwrap();
        let queues = stats.to_queues();
        assert_eq!(queues.solo.unwrap().to_string(), "Платина III · 42 LP · 20W / 18L · 52.6%");
        assert_eq!(queues.flex, None, "пустой тир = без ранга");
    }

    /// Форма ответа истории матчей — с настоящего клиента (значения изменены).
    #[test]
    fn converts_match_history() {
        let json = r#"{"accountId": 1, "platformId": "RU", "games": {
            "gameBeginDate": "", "gameCount": 20, "gameEndDate": "", "gameIndexBegin": 0, "gameIndexEnd": 4,
            "games": [
              {"gameId": 100, "platformId": "RU", "gameCreation": 1793933264853, "gameDuration": 67,
               "queueId": 420, "gameMode": "CLASSIC", "mapId": 11,
               "participants": [{"participantId": 1, "championId": 36, "teamId": 100,
                  "stats": {"kills": 0, "deaths": 0, "assists": 0, "win": true,
                            "gameEndedInEarlySurrender": true, "goldEarned": 500}}],
               "participantIdentities": [{"participantId": 1, "player": {"puuid": "p"}}]},
              {"gameId": 101, "platformId": "RU", "gameCreation": 1793934757581, "gameDuration": 1819,
               "queueId": 450,
               "participants": [{"participantId": 1, "championId": 42,
                  "stats": {"kills": 15, "deaths": 11, "assists": 9, "win": false}}]}
            ]}}"#;
        let history: LcuMatchHistory = serde_json::from_str(json).unwrap();
        let matches = history.to_summaries();
        assert_eq!(matches.len(), 2);
        // Новые первыми, даже если клиент прислал в другом порядке.
        assert_eq!(matches[0].id, "RU_101");
        assert_eq!((matches[0].me.champion_id, matches[0].win, matches[0].kda().as_str()), (42, false, "15/11/9"));
        assert_eq!(matches[0].queue_label(), "ARAM");
        assert!(matches[1].remake, "игра 67 секунд — ремейк");
        assert_eq!(matches[1].played_at, 1793933264);
    }

    /// Свою роль берём по номеру игрока, а не из догадки клиента.
    #[test]
    fn history_role_comes_from_the_participant_number() {
        let game = |queue: i32, number: i32, lane: &str, role: &str| {
            format!(
                r#"{{"gameId": {queue}{number}, "platformId": "RU", "queueId": {queue}, "participants": [
                    {{"participantId": {number}, "timeline": {{"lane": "{lane}", "role": "{role}"}}}}]}}"#
            )
        };
        let roles = |games: &[String]| -> Vec<String> {
            let json = format!(r#"{{"games": {{"games": [{}]}}}}"#, games.join(","));
            let history: LcuMatchHistory = serde_json::from_str(&json).unwrap();
            history.all_summaries().into_iter().map(|m| m.me.position).collect()
        };
        assert_eq!(
            roles(&[
                game(420, 1, "JUNGLE", "NONE"),
                game(420, 9, "NONE", "SUPPORT"),
                game(480, 9, "TOP", "SOLO"),
                game(2400, 3, "MIDDLE", "SOLO"),
            ]),
            ["top", "bottom", "top", ""],
            "в быстрой игре верим клиенту, в ARAM линий нет"
        );
        // Номеров клиент не проставил — остаётся его догадка.
        assert_eq!(roles(&[game(420, 1, "JUNGLE", "NONE"), game(440, 1, "MIDDLE", "SOLO")]), ["jungle", "middle"]);
    }

    /// Подробности одной игры: `/lol-match-history/v1/games/{gameId}` (форма как у клиента).
    #[test]
    fn converts_game_details() {
        let json = r#"{"gameId": 7, "platformId": "RU", "gameCreation": 1000000, "gameDuration": 1500, "queueId": 420,
            "participants": [
              {"participantId": 1, "teamId": 100, "championId": 42,
               "stats": {"kills": 4, "deaths": 1, "assists": 6, "win": false, "champLevel": 15,
                         "totalMinionsKilled": 150, "neutralMinionsKilled": 10, "goldEarned": 11000,
                         "totalDamageDealtToChampions": 20000, "item0": 3031}},
              {"participantId": 6, "teamId": 200, "championId": 1,
               "stats": {"kills": 9, "deaths": 4, "assists": 2, "win": true}}
            ],
            "participantIdentities": [
              {"participantId": 6, "player": {"puuid": "enemy", "gameName": "Враг", "tagLine": "RU1"}},
              {"participantId": 1, "player": {"puuid": "me", "gameName": "Я", "tagLine": "RU2"}}
            ],
            "teams": [{"teamId": 100, "win": "Fail", "towerKills": 3}, {"teamId": 200, "win": "Win", "towerKills": 8, "dragonKills": 2}]}"#;
        let game: LcuGame = serde_json::from_str(json).unwrap();
        let d = game.details(Some("me"));
        assert_eq!(d.id, "RU_7");
        assert_eq!(d.teams.len(), 2);
        let mine = &d.teams[0];
        assert!(mine.is_mine() && !mine.win);
        assert_eq!(mine.towers, 3);
        assert_eq!(mine.players[0].riot_id.as_ref().unwrap().to_string(), "Я#RU2");
        assert_eq!((mine.players[0].stats.cs, mine.players[0].stats.items[0]), (160, 3031));
        let enemy = &d.teams[1];
        assert!(enemy.win && !enemy.players[0].is_me);
        assert_eq!((enemy.towers, enemy.dragons, enemy.kills()), (8, 2, 9));
    }

    /// Роли в подробностях — по местам в команде; ботинки стрелка — из ячейки роли.
    #[test]
    fn details_take_roles_from_places() {
        let players: Vec<String> = (1..=10)
            .map(|n| {
                let item = if n % 5 == 4 { 3006 } else { 1206 };
                format!(
                    r#"{{"participantId": {n}, "teamId": {}, "stats": {{"roleBoundItem": {item}}},
                        "timeline": {{"lane": "JUNGLE", "role": "NONE"}}}}"#,
                    if n <= 5 { 100 } else { 200 }
                )
            })
            .collect();
        let json = format!(r#"{{"gameId": 9, "platformId": "RU", "queueId": 420, "participants": [{}]}}"#, players.join(","));
        let details = serde_json::from_str::<LcuGame>(&json).unwrap().details(None);
        for team in &details.teams {
            let lines: Vec<(&str, i32)> = team.players.iter().map(|p| (p.stats.position.as_str(), p.stats.role_item)).collect();
            assert_eq!(lines, [("top", 0), ("jungle", 0), ("middle", 0), ("bottom", 3006), ("utility", 0)]);
        }
        assert!(!details.is_outdated());
    }

    /// Арена в ответе клиента: номер маленькой команды и место лежат в показателях игрока.
    #[test]
    fn converts_arena_details() {
        let json = r#"{"gameId": 8, "platformId": "RU", "queueId": 1750,
            "participants": [
              {"participantId": 1, "teamId": 100, "stats": {"win": true, "playerSubteamId": 2, "subteamPlacement": 1}},
              {"participantId": 2, "teamId": 100, "stats": {"win": true, "playerSubteamId": 1, "subteamPlacement": 2}},
              {"participantId": 3, "teamId": 200, "stats": {"win": false, "playerSubteamId": 3, "subteamPlacement": 3}},
              {"participantId": 4, "teamId": 100, "stats": {"win": true, "playerSubteamId": 1, "subteamPlacement": 2}}
            ],
            "participantIdentities": [
              {"participantId": 1, "player": {"puuid": "a", "gameName": "Первый", "tagLine": "RU1"}},
              {"participantId": 2, "player": {"puuid": "me", "gameName": "Я", "tagLine": "RU1"}},
              {"participantId": 3, "player": {"puuid": "b", "gameName": "Третий", "tagLine": "RU1"}},
              {"participantId": 4, "player": {"puuid": "c", "gameName": "Напарник", "tagLine": "RU1"}}
            ]}"#;
        let game: LcuGame = serde_json::from_str(json).unwrap();
        let d = game.details(Some("me"));
        let teams: Vec<(bool, Vec<&str>)> = d
            .teams
            .iter()
            .map(|t| (t.win, t.players.iter().map(|p| p.riot_id.as_ref().unwrap().game_name.as_str()).collect()))
            .collect();
        assert_eq!(teams, [(true, vec!["Я", "Напарник"]), (true, vec!["Первый"]), (false, vec!["Третий"])]);
    }

    #[test]
    fn apex_tier_without_division() {
        let json = r#"{"queues":[{"queueType":"RANKED_FLEX_SR","tier":"MASTER","division":"NA",
            "leaguePoints":120,"wins":50,"losses":40}]}"#;
        let stats: LcuRankedStats = serde_json::from_str(json).unwrap();
        assert_eq!(stats.to_queues().flex.unwrap().rank_label(), "Мастер");
    }
}
