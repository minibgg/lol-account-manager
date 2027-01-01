//! SQLite: аккаунты (БЕЗ секретов), кэш профилей и рангов, настройки.
//!
//! Логины и пароли сюда не попадают никогда — только флаги «есть логин / есть пароль»
//! и `secret_ref` — случайный UUID, по которому запись ищется в системном хранилище.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params};
use tracing::{info, warn};

use crate::ban::Ban;
use crate::error::{AppError, AppResult};
use crate::history::{self, DAY, HISTORY_DAYS, Queue, RankPoint, RankedGame};
use crate::lobby::Meeting;
use crate::penalty::Penalty;
use crate::riot::models::{FETCH_MATCHES, RECENT_MATCHES, has_assigned_roles, has_lanes, teams_known};
use crate::riot::{
    AccountSnapshot, DataSource, Division, MatchDetails, MatchSummary, RankedQueues, RankedStats, Region,
    RiotId, Tier,
};

pub type AccountId = i64;

/// Другой игрок в игре из архива (см. [`Db::archived_players`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedPlayer {
    /// `None` — имя скрыто или неизвестно.
    pub riot_id: Option<RiotId>,
    /// Название чемпиона (как его записал клиент или Riot API).
    pub champion: String,
    /// В команде аккаунта.
    pub ally: bool,
}

/// Миграции схемы. Номер версии = индекс + 1; текущая версия хранится в
/// `PRAGMA user_version`. Новые изменения схемы — только НОВЫМИ элементами в конце,
/// старые не трогаем: у пользователей они уже применены.
const MIGRATIONS: &[&str] = &[
    // v1
    r#"
    CREATE TABLE accounts (
        id            INTEGER PRIMARY KEY AUTOINCREMENT,
        game_name     TEXT    NOT NULL,
        tag_line      TEXT    NOT NULL,
        region        TEXT    NOT NULL,
        puuid         TEXT,
        note          TEXT    NOT NULL DEFAULT '',
        tags          TEXT    NOT NULL DEFAULT '[]',  -- JSON-массив строк
        secret_ref    TEXT    NOT NULL UNIQUE,        -- UUID записи в keyring (это НЕ секрет)
        has_login     INTEGER NOT NULL DEFAULT 0,
        has_password  INTEGER NOT NULL DEFAULT 0,
        created_at    INTEGER NOT NULL                -- unix-время, секунды
    );
    CREATE UNIQUE INDEX accounts_puuid ON accounts(puuid) WHERE puuid IS NOT NULL;

    CREATE TABLE account_cache (
        account_id      INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
        profile_icon_id INTEGER NOT NULL,
        summoner_level  INTEGER NOT NULL,
        ranked_json     TEXT    NOT NULL,
        fetched_at      INTEGER NOT NULL
    );

    CREATE TABLE settings (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
    "#,
    // v2: PUUID из клиента League (LCU). Он отличается от PUUID Riot API,
    // поэтому хранится отдельно (см. riot::DataSource).
    r#"
    ALTER TABLE accounts ADD COLUMN lcu_puuid TEXT;
    CREATE UNIQUE INDEX accounts_lcu_puuid ON accounts(lcu_puuid) WHERE lcu_puuid IS NOT NULL;
    "#,
    // v3: последние игры (JSON-массив MatchSummary). NULL — ещё не загружались.
    r#"
    ALTER TABLE account_cache ADD COLUMN matches_json TEXT;
    "#,
    // v4: история рангов — строка на каждое изменение ранга в очереди (см. history.rs).
    r#"
    CREATE TABLE rank_history (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        queue      TEXT    NOT NULL,  -- 'solo' | 'flex'
        tier       TEXT    NOT NULL,  -- 'GOLD'
        division   TEXT    NOT NULL,  -- 'II'
        lp         INTEGER NOT NULL,
        wins       INTEGER NOT NULL,
        losses     INTEGER,           -- NULL — неизвестно (клиент League скрывает)
        taken_at   INTEGER NOT NULL   -- unix-время, секунды
    );
    CREATE INDEX rank_history_account ON rank_history(account_id, taken_at);
    "#,
    // v5: архив игр — каждая игра, которую приложение видело, без ограничения количества.
    // summary_json — MatchSummary (игра глазами аккаунта), details_json — MatchDetails
    // (обе команды; NULL — ещё не загружены). Игры из кэша последних переносит сюда
    // `archive_cached_matches` сразу после миграции.
    r#"
    CREATE TABLE matches (
        account_id   INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
        match_id     TEXT    NOT NULL,
        played_at    INTEGER NOT NULL,
        summary_json TEXT    NOT NULL,
        details_json TEXT,
        PRIMARY KEY (account_id, match_id)
    );
    CREATE INDEX matches_played ON matches(account_id, played_at);
    "#,
    // v6: друзья — игроки, добавленные только по Riot ID (вкладка «Друзья»): без логина
    // и пароля; в «общие игры» лобби, сводку и предупреждения о сгорании не попадают.
    r#"
    ALTER TABLE accounts ADD COLUMN friend INTEGER NOT NULL DEFAULT 0;
    "#,
    // v7: бан аккаунта (JSON, см. ban.rs). NULL — бана нет или о нём не знаем.
    r#"
    ALTER TABLE accounts ADD COLUMN ban_json TEXT;
    "#,
    // v8: карточки наказаний (JSON-массив, см. penalty.rs). NULL — ни одной не видели.
    r#"
    ALTER TABLE accounts ADD COLUMN penalties_json TEXT;
    "#,
];

/// За сколько дней загружаем время ранговых игр вместе со списком аккаунтов.
/// С запасом: самый большой запас дней до сгорания ранга — 28.
pub const RANKED_GAMES_DAYS: i64 = 180;

/// С этой версии схемы есть архив игр.
const ARCHIVE_VERSION: i64 = 5;

/// Точки истории за последние HISTORY_DAYS дней и по одной (последней) до этого — с какого
/// ранга начинался период. ?1 — граница по времени, ?2 — аккаунт (NULL — все).
/// Во втором SELECT у SQLite особое правило: при MAX() остальные столбцы берутся из той же
/// строки, где максимум.
const SELECT_HISTORY: &str = "
    SELECT account_id, queue, tier, division, lp, wins, losses, taken_at, id
    FROM rank_history
    WHERE taken_at >= ?1 AND (?2 IS NULL OR account_id = ?2)
    UNION ALL
    SELECT account_id, queue, tier, division, lp, wins, losses, MAX(taken_at) AS taken_at, id
    FROM rank_history
    WHERE taken_at < ?1 AND (?2 IS NULL OR account_id = ?2)
    GROUP BY account_id, queue
    ORDER BY taken_at, id";

const SELECT_ACCOUNT: &str = "
    SELECT a.id, a.game_name, a.tag_line, a.region, a.puuid, a.lcu_puuid, a.note, a.tags, a.secret_ref,
           a.has_login, a.has_password, a.created_at, a.friend, a.ban_json,
           c.profile_icon_id, c.summoner_level, c.ranked_json, c.matches_json, c.fetched_at,
           (SELECT COUNT(*) FROM matches m WHERE m.account_id = a.id) AS archived_games
    FROM accounts a
    LEFT JOIN account_cache c ON c.account_id = a.id";

/// Аккаунт, как он хранится у нас (без секретов).
#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    pub id: AccountId,
    pub riot_id: RiotId,
    pub region: Region,
    /// PUUID Riot API. Появляется после первого обновления через Riot API.
    pub puuid: Option<String>,
    /// PUUID клиента League. Появляется после первого обновления через клиент.
    pub lcu_puuid: Option<String>,
    pub note: String,
    pub tags: Vec<String>,
    /// Имя записи в системном хранилище паролей. Не секрет — просто идентификатор.
    pub secret_ref: String,
    pub has_login: bool,
    pub has_password: bool,
    pub created_at: i64,
    /// Друг (вкладка «Друзья»), а не свой аккаунт.
    pub friend: bool,
    /// Бан, о котором мы знаем; может быть уже закончившимся — см. [`crate::ban::active`].
    pub ban: Option<Ban>,
    /// Последние полученные данные — чтобы показывать их без сети.
    pub cache: Option<CachedProfile>,
    /// Как менялись ранги (обе очереди вперемешку, по порядку времени): последние
    /// [`HISTORY_DAYS`] дней и по одной точке до этого.
    pub history: Vec<RankPoint>,
    /// Сколько игр в архиве (сами игры — `Db::archived_matches`, по запросу).
    pub archived_games: usize,
    /// Ранговые игры за последние [`RANKED_GAMES_DAYS`] дней, от старых к новым: по ним
    /// считается сессия (history.rs) и оценивается сгорание ранга (decay.rs).
    pub ranked_games: Vec<RankedGame>,
}

impl Account {
    /// Текущая игровая сессия, см. [`history::session`].
    pub fn session(&self, now: i64) -> Option<history::Session> {
        // Ранг могли увидеть в клиенте раньше, чем аккаунт добавили в список (см. guest.rs).
        let since = self.history.first().map_or(self.created_at, |p| p.taken_at.min(self.created_at));
        history::session(&self.history, &self.ranked_games, since, now)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CachedProfile {
    pub profile_icon_id: i32,
    pub summoner_level: i64,
    pub ranked: RankedQueues,
    /// Последние игры, новые первыми. `None` — ещё не загружались, пустой список — игр нет.
    pub matches: Option<Vec<MatchSummary>>,
    /// Когда получены (unix-время, секунды).
    pub fetched_at: i64,
}

impl CachedProfile {
    /// «Последние игры» на главном экране: без тренировок и своих игр, новые первыми.
    /// Место в этом списке — это и номер игры для клавиш 1–5. `None` — ещё не загружались.
    pub fn recent_games(&self) -> Option<Vec<&MatchSummary>> {
        let games = self.matches.as_ref()?;
        Some(games.iter().filter(|g| !g.is_custom()).take(RECENT_MATCHES).collect())
    }
}

/// Поля формы «Добавить / Изменить аккаунт» (без логина и пароля).
#[derive(Debug, Clone, PartialEq)]
pub struct AccountInput {
    pub riot_id: RiotId,
    pub region: Region,
    pub note: String,
    pub tags: Vec<String>,
    /// Друг (вкладка «Друзья»), а не свой аккаунт.
    pub friend: bool,
}

pub struct Db {
    conn: Connection,
}

impl Db {
    /// Открывает (или создаёт) файл базы и применяет миграции.
    pub fn open(path: &Path) -> AppResult<Self> {
        Self::init(Connection::open(path)?)
    }

    /// База в памяти — для тестов.
    pub fn open_in_memory() -> AppResult<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> AppResult<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        // Внешние ключи в SQLite выключены по умолчанию — без этого не сработает
        // ON DELETE CASCADE (удаление кэша вместе с аккаунтом).
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        let mut db = Self { conn };
        db.migrate()?;
        Ok(db)
    }

    pub fn schema_version(&self) -> AppResult<i64> {
        Ok(self
            .conn
            .query_row("SELECT user_version FROM pragma_user_version", [], |r| r.get(0))?)
    }

    fn migrate(&mut self) -> AppResult<()> {
        let current = self.schema_version()?;
        let latest = MIGRATIONS.len() as i64;
        if current > latest {
            return Err(AppError::Database(format!(
                "база создана более новой версией приложения (схема v{current})"
            )));
        }
        for (index, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
            let version = index as i64 + 1;
            // Транзакция: либо миграция применится целиком, либо не применится вовсе.
            // Если до commit() случится ошибка, `tx` уничтожится (drop) и всё откатится само.
            let tx = self.conn.transaction()?;
            tx.execute_batch(sql)?;
            tx.execute_batch(&format!("PRAGMA user_version = {version};"))?;
            tx.commit()?;
            info!(version, "применена миграция базы данных");
        }
        // Архив только что появился — переносим в него игры, которые уже лежат в кэше.
        // (В Rust, а не в SQL: JSON разбирает serde, испорченные записи просто пропускаются.)
        if current < ARCHIVE_VERSION && latest >= ARCHIVE_VERSION {
            self.archive_cached_matches()?;
        }
        Ok(())
    }

    /// Игры из кэша последних (`account_cache.matches_json`) — в архив.
    fn archive_cached_matches(&mut self) -> AppResult<()> {
        let cached = self.cached_matches()?;
        let tx = self.conn.transaction()?;
        for (account_id, games) in cached {
            for game in &games {
                archive_summary(&tx, account_id, game)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Последние игры из кэша всех аккаунтов. Испорченные записи пропускаются.
    fn cached_matches(&self) -> AppResult<Vec<(AccountId, Vec<MatchSummary>)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT account_id, matches_json FROM account_cache WHERE matches_json IS NOT NULL")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<(AccountId, String)>, _>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(id, json)| Some((id, serde_json::from_str(&json).ok()?)))
            .collect())
    }

    // ----- Аккаунты ---------------------------------------------------------

    pub fn list_accounts(&self) -> AppResult<Vec<Account>> {
        let mut stmt = self.conn.prepare(&format!("{SELECT_ACCOUNT} ORDER BY a.id"))?;
        // query_and_then отдаёт итератор из AppResult<Account>.
        // collect() в AppResult<Vec<_>> соберёт все строки или вернёт первую ошибку.
        let mut accounts = stmt
            .query_and_then([], account_from_row)?
            .collect::<AppResult<Vec<_>>>()?;
        let mut histories = self.rank_history(None)?;
        let mut ranked_games = self.ranked_games(None)?;
        for account in &mut accounts {
            // remove — забрать из словаря (без копирования); нет истории — пустой список.
            account.history = histories.remove(&account.id).unwrap_or_default();
            account.ranked_games = ranked_games.remove(&account.id).unwrap_or_default();
        }
        Ok(accounts)
    }

    pub fn get_account(&self, id: AccountId) -> AppResult<Account> {
        let mut stmt = self.conn.prepare(&format!("{SELECT_ACCOUNT} WHERE a.id = ?1"))?;
        let mut rows = stmt.query_and_then([id], account_from_row)?;
        // next() даёт Option<AppResult<Account>> — «строка есть?» и «прочиталась ли она?».
        // ok_or: нет строки → AccountMissing. Два `?`: первый проверяет наличие строки,
        // второй — что строка прочиталась без ошибки.
        let mut account = rows.next().ok_or(AppError::AccountMissing)??;
        account.history = self.rank_history(Some(id))?.remove(&id).unwrap_or_default();
        account.ranked_games = self.ranked_games(Some(id))?.remove(&id).unwrap_or_default();
        Ok(account)
    }

    /// Недавние ранговые игры из архива по аккаунтам (одного или всех — `None`).
    /// Очередь, итог и признак ремейка лежат внутри JSON игры — их достаёт сам SQLite
    /// (`json_extract`). Ремейки не считаются: такая игра ранг не меняет и не «продлевает».
    fn ranked_games(&self, account: Option<AccountId>) -> AppResult<HashMap<AccountId, Vec<RankedGame>>> {
        let since = unix_now() - RANKED_GAMES_DAYS * DAY;
        let mut stmt = self.conn.prepare(
            "SELECT account_id, played_at, json_extract(summary_json, '$.queue_id') AS queue_id,
                    COALESCE(json_extract(summary_json, '$.duration_secs'), 0) AS duration_secs,
                    COALESCE(json_extract(summary_json, '$.win'), 0) AS win
             FROM matches
             WHERE played_at >= ?1 AND (?2 IS NULL OR account_id = ?2)
               AND json_extract(summary_json, '$.queue_id') IN (420, 440)
               AND COALESCE(json_extract(summary_json, '$.remake'), 0) = 0
             ORDER BY played_at",
        )?;
        let mut rows = stmt.query(params![since, account])?;
        let mut out: HashMap<AccountId, Vec<RankedGame>> = HashMap::new();
        while let Some(row) = rows.next()? {
            let account_id: AccountId = row.get("account_id")?;
            if let Some(queue) = Queue::from_queue_id(row.get("queue_id")?) {
                let started_at: i64 = row.get("played_at")?;
                let ended_at = started_at + row.get::<_, i64>("duration_secs")?;
                out.entry(account_id).or_default().push(RankedGame { queue, started_at, ended_at, win: row.get("win")? });
            }
        }
        Ok(out)
    }

    /// История рангов по аккаунтам (одного или всех — `None`), см. [`SELECT_HISTORY`].
    fn rank_history(&self, account: Option<AccountId>) -> AppResult<HashMap<AccountId, Vec<RankPoint>>> {
        let since = unix_now() - HISTORY_DAYS * DAY;
        let mut stmt = self.conn.prepare(SELECT_HISTORY)?;
        let mut rows = stmt.query(params![since, account])?;
        let mut out: HashMap<AccountId, Vec<RankPoint>> = HashMap::new();
        while let Some(row) = rows.next()? {
            let account_id: AccountId = row.get("account_id")?;
            match point_from_row(row)? {
                // entry().or_default() — список аккаунта (создать пустой, если его ещё нет).
                Some(point) => out.entry(account_id).or_default().push(point),
                None => warn!(account_id, "точка истории рангов не распознана — пропускаем"),
            }
        }
        Ok(out)
    }

    pub fn insert_account(&mut self, input: &AccountInput) -> AppResult<Account> {
        self.ensure_unique(&input.riot_id, input.region, None)?;
        let secret_ref = uuid::Uuid::new_v4().to_string();
        self.conn.execute(
            "INSERT INTO accounts (game_name, tag_line, region, note, tags, secret_ref, created_at, friend)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                input.riot_id.game_name,
                input.riot_id.tag_line,
                input.region.label(),
                input.note.trim(),
                tags_json(&input.tags),
                secret_ref,
                unix_now(),
                input.friend,
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_account(id)
    }

    /// `same_player` — проверено, что новый Riot ID или регион у того же игрока (сменил ник):
    /// тогда PUUID, история и архив остаются. Иначе при смене Riot ID они стираются.
    pub fn update_account(&mut self, id: AccountId, input: &AccountInput, same_player: bool) -> AppResult<Account> {
        let old = self.get_account(id)?;
        self.ensure_unique(&input.riot_id, input.region, Some(id))?;

        // Другой Riot ID или регион — по сути другой аккаунт: старые PUUID и кэш не годятся.
        // Смена только регистра букв («faker» → «Faker») — тот же аккаунт.
        let identity_changed =
            !same_riot_id(&old.riot_id, &input.riot_id) || old.region != input.region;

        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE accounts SET game_name = ?1, tag_line = ?2, region = ?3, note = ?4, tags = ?5, friend = ?6
             WHERE id = ?7",
            params![
                input.riot_id.game_name,
                input.riot_id.tag_line,
                input.region.label(),
                input.note.trim(),
                tags_json(&input.tags),
                input.friend,
                id,
            ],
        )?;
        if identity_changed && !same_player {
            tx.execute(
                "UPDATE accounts SET puuid = NULL, lcu_puuid = NULL, ban_json = NULL, penalties_json = NULL WHERE id = ?1",
                [id],
            )?;
            tx.execute("DELETE FROM account_cache WHERE account_id = ?1", [id])?;
            tx.execute("DELETE FROM rank_history WHERE account_id = ?1", [id])?;
            tx.execute("DELETE FROM matches WHERE account_id = ?1", [id])?;
        }
        tx.commit()?;
        self.get_account(id)
    }

    /// Записать бан аккаунта (`None` — бана нет).
    pub fn set_ban(&mut self, id: AccountId, ban: Option<&Ban>) -> AppResult<()> {
        let json = ban.map(to_json).transpose()?;
        self.conn
            .execute("UPDATE accounts SET ban_json = ?1 WHERE id = ?2", params![json, id])?;
        Ok(())
    }

    /// Карточки наказаний, новые первыми. Испорченная запись — то же, что её нет.
    pub fn penalties(&self, id: AccountId) -> AppResult<Vec<Penalty>> {
        let json: Option<String> = self
            .conn
            .query_row("SELECT penalties_json FROM accounts WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .flatten();
        Ok(json.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default())
    }

    pub fn set_penalties(&mut self, id: AccountId, penalties: &[Penalty]) -> AppResult<()> {
        let json = to_json(&penalties)?;
        self.conn
            .execute("UPDATE accounts SET penalties_json = ?1 WHERE id = ?2", params![json, id])?;
        Ok(())
    }

    pub fn delete_account(&mut self, id: AccountId) -> AppResult<()> {
        // Кэш удалится сам благодаря ON DELETE CASCADE.
        let deleted = self.conn.execute("DELETE FROM accounts WHERE id = ?1", [id])?;
        if deleted == 0 {
            return Err(AppError::AccountMissing);
        }
        // Инвентарь аккаунта хранится в настройках (см. backend::inventory).
        self.conn
            .execute("DELETE FROM settings WHERE key = ?1", [format!("inventory_{id}")])?;
        Ok(())
    }

    pub fn set_credential_flags(
        &mut self,
        id: AccountId,
        has_login: bool,
        has_password: bool,
    ) -> AppResult<()> {
        self.conn.execute(
            "UPDATE accounts SET has_login = ?1, has_password = ?2 WHERE id = ?3",
            params![has_login, has_password, id],
        )?;
        Ok(())
    }

    /// Сохраняет результат обновления: PUUID источника, актуальный Riot ID и кэш.
    pub fn save_snapshot(
        &mut self,
        id: AccountId,
        snapshot: &AccountSnapshot,
        fetched_at: i64,
    ) -> AppResult<()> {
        // У каждого источника свой PUUID — и свой столбец. Имя столбца подставляем
        // в SQL через format!: это безопасно, оно берётся только из этих двух констант,
        // а не из пользовательского ввода.
        let column = match snapshot.source {
            DataSource::RiotApi => "puuid",
            DataSource::Lcu => "lcu_puuid",
        };

        // Тот же Riot-аккаунт уже есть в списке под другой записью?
        let other: Option<AccountId> = self
            .conn
            .query_row(
                &format!("SELECT id FROM accounts WHERE {column} = ?1 AND id <> ?2"),
                params![snapshot.puuid, id],
                |r| r.get(0),
            )
            .optional()?;
        if other.is_some() {
            return Err(AppError::DuplicateAccount);
        }

        let ranked_json = to_json(&snapshot.ranked)?;
        let tx = self.conn.transaction()?;
        let updated = tx.execute(
            &format!("UPDATE accounts SET {column} = ?1, game_name = ?2, tag_line = ?3 WHERE id = ?4"),
            params![
                snapshot.puuid,
                snapshot.riot_id.game_name,
                snapshot.riot_id.tag_line,
                id
            ],
        )?;
        if updated == 0 {
            return Err(AppError::AccountMissing); // tx откатится при выходе из функции
        }
        // Архив: все пришедшие игры (без ограничения количества) и их подробности.
        for game in snapshot.matches.iter().flatten() {
            archive_summary(&tx, id, game)?;
        }
        for details in &snapshot.details {
            archive_details(&tx, id, details)?;
        }
        // В кэш — только последние. None — игры не загрузились: в UPSERT ниже COALESCE оставит
        // прежние. `transpose`: Option<Result<T>> → Result<Option<T>>, чтобы сработал `?`.
        let recent = snapshot
            .matches
            .as_ref()
            .map(|games| as_archived(&tx, id, &games[..games.len().min(FETCH_MATCHES)]))
            .transpose()?;
        let matches_json = recent.as_ref().map(to_json).transpose()?;
        // UPSERT: вставить строку кэша или обновить существующую.
        // COALESCE(a, b) — первое не-NULL значение: новых игр нет → остаются старые.
        tx.execute(
            "INSERT INTO account_cache (account_id, profile_icon_id, summoner_level, ranked_json, matches_json, fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(account_id) DO UPDATE SET
                 profile_icon_id = excluded.profile_icon_id,
                 summoner_level  = excluded.summoner_level,
                 ranked_json     = excluded.ranked_json,
                 matches_json    = COALESCE(excluded.matches_json, account_cache.matches_json),
                 fetched_at      = excluded.fetched_at",
            params![
                id,
                snapshot.profile_icon_id,
                snapshot.summoner_level,
                ranked_json,
                matches_json,
                fetched_at
            ],
        )?;
        // История: новая точка, только если ранг в очереди изменился с прошлой записи.
        for queue in Queue::ALL {
            let Some(stats) = queue.stats(&snapshot.ranked) else {
                continue; // без ранга (или сезон сбросился) — точку не пишем
            };
            let last = last_point(&tx, id, queue)?;
            if last.is_none_or(|last| history::has_progress(&last, stats)) {
                insert_point(&tx, id, queue, stats, fetched_at)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Точки истории, накопленные до того, как аккаунт добавили (см. guest.rs).
    pub fn add_history(&mut self, id: AccountId, points: &[history::RankPoint]) -> AppResult<()> {
        let tx = self.conn.transaction()?;
        for point in points {
            insert_point(&tx, id, point.queue, &point.stats, point.taken_at)?;
        }
        tx.commit()?;
        Ok(())
    }

    // ----- Архив игр --------------------------------------------------------

    /// Все сохранённые игры аккаунта, новые первыми. `limit` — не больше стольких.
    /// Испорченные записи пропускаются.
    pub fn archived_matches(&self, id: AccountId, limit: Option<usize>) -> AppResult<Vec<MatchSummary>> {
        // LIMIT -1 в SQLite — «без ограничения».
        let limit = limit.map_or(-1, |l| l as i64);
        let mut stmt = self.conn.prepare(
            "SELECT summary_json FROM matches WHERE account_id = ?1
             ORDER BY played_at DESC, match_id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![id, limit], |r| r.get::<_, String>(0))?;
        let mut games = Vec::new();
        for json in rows {
            match serde_json::from_str::<MatchSummary>(&json?) {
                Ok(game) => games.push(game),
                Err(e) => warn!(error = %e, "игра в архиве повреждена — пропускаем"),
            }
        }
        Ok(games)
    }

    /// Подробности сохранённой игры (обе команды). `None` — ещё не сохранены.
    pub fn archived_details(&self, id: AccountId, match_id: &str) -> AppResult<Option<MatchDetails>> {
        let json: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT details_json FROM matches WHERE account_id = ?1 AND match_id = ?2",
                params![id, match_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json.flatten().and_then(|json| serde_json::from_str(&json).ok()))
    }

    /// Сохранить подробности игры, которая уже есть в архиве.
    pub fn save_details(&mut self, id: AccountId, details: &MatchDetails) -> AppResult<()> {
        archive_details(&self.conn, id, details)
    }

    /// Номера игр архива, у которых уже есть подробности, — их загрузка истории пропускает.
    /// Старых записей Арены (см. [`teams_known`]) здесь нет: их она возьмёт заново.
    pub fn matches_with_details(&self, id: AccountId) -> AppResult<HashSet<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT match_id, details_json FROM matches
             WHERE account_id = ?1 AND details_json IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut ids = HashSet::new();
        for row in rows {
            let (match_id, json) = row?;
            let outdated = serde_json::from_str::<slim::Details>(&json).is_ok_and(|d| !d.teams_known());
            if !outdated {
                ids.insert(match_id);
            }
        }
        Ok(ids)
    }

    /// Сохранить игру целиком — итог и подробности (загрузка старой истории).
    pub fn archive_game(&mut self, id: AccountId, game: &MatchSummary, details: &MatchDetails) -> AppResult<()> {
        let tx = self.conn.transaction()?;
        archive_summary(&tx, id, game)?;
        archive_details(&tx, id, details)?;
        tx.commit()?;
        Ok(())
    }

    /// Игры архива без подробностей, новые первыми — их догружает фоновый поток.
    pub fn matches_without_details(&self, id: AccountId, limit: usize) -> AppResult<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT match_id FROM matches WHERE account_id = ?1 AND details_json IS NULL
             ORDER BY played_at DESC LIMIT ?2",
        )?;
        let ids = stmt
            .query_map(params![id, limit as i64], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(ids)
    }

    /// Чинит записи архива, сохранённые до версии 0.6.20: роли там такие, как их угадал клиент
    /// League, а у игр из клиента могло не быть названий чемпионов. Просматривает до `limit`
    /// записей после записи `after` (0 — с начала). Возвращает номер последней (`None` — записи
    /// кончились) и сколько исправлено. Исправленную запись второй раз не меняет.
    pub fn repair_games(
        &mut self,
        after: i64,
        limit: usize,
        names: &HashMap<i32, String>,
    ) -> AppResult<(Option<i64>, usize)> {
        let rows: Vec<(i64, String, Option<String>)> = {
            let mut stmt = self.conn.prepare(
                "SELECT rowid, summary_json, details_json FROM matches WHERE rowid > ?1 ORDER BY rowid LIMIT ?2",
            )?;
            stmt.query_map(params![after, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?
        };
        let last = rows.last().map(|(rowid, ..)| *rowid);
        let mut fixed = 0;
        let tx = self.conn.transaction()?;
        for (rowid, summary_json, details_json) in rows {
            let details = details_json.and_then(|json| serde_json::from_str::<MatchDetails>(&json).ok());
            let new_details = details.map(|mut details| {
                let mut changed = details.repair_roles();
                for player in details.players_mut() {
                    changed |= player.stats.name_champion(names);
                }
                (details, changed)
            });
            if let Some((details, true)) = &new_details {
                tx.execute("UPDATE matches SET details_json = ?2 WHERE rowid = ?1", params![rowid, to_json(details)?])?;
            }
            // Испорченную запись не трогаем.
            let Ok(old) = serde_json::from_str::<MatchSummary>(&summary_json) else {
                continue;
            };
            let mut summary = old.clone();
            if let Some(role) = new_details.as_ref().and_then(|(details, _)| own_role(details)) {
                summary.me.position = role.to_string();
            } else if !has_lanes(summary.queue_id) {
                summary.me.position.clear();
            }
            summary.me.name_champion(names);
            if summary != old {
                tx.execute("UPDATE matches SET summary_json = ?2 WHERE rowid = ?1", params![rowid, to_json(&summary)?])?;
            }
            fixed += usize::from(summary != old || new_details.is_some_and(|(_, changed)| changed));
        }
        tx.commit()?;
        Ok((last, fixed))
    }

    /// Последние игры в кэше — такими, какие они в архиве (после [`Self::repair_games`]).
    pub fn repair_cached_games(&mut self) -> AppResult<()> {
        let cached = self.cached_matches()?;
        let tx = self.conn.transaction()?;
        for (id, games) in cached {
            let json = to_json(&as_archived(&tx, id, &games)?)?;
            tx.execute("UPDATE account_cache SET matches_json = ?2 WHERE account_id = ?1", params![id, json])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Другие игроки в играх аккаунта (кроме него самого) — для «напарников» в окне
    /// «Профиль» и поиска по нику и чемпиону во «Всех играх»: номер игры → игроки.
    /// Только игры с подробностями. Свою команду узнаём по отметке `is_me`, а не по
    /// порядку команд: так надёжнее для старых записей архива. Где команды неизвестны
    /// (см. [`teams_known`]), союзников нет.
    ///
    /// JSON подробностей разбираем здесь, в Rust, и только нужные поля (см. [`slim`]):
    /// так в разы быстрее, чем `json_each`/`json_extract` в SQL, а база всё это время
    /// занята (обновления и загрузка истории ждут).
    pub fn archived_players(&self, id: AccountId) -> AppResult<HashMap<String, Vec<ArchivedPlayer>>> {
        let mut stmt = self.conn.prepare(
            "SELECT match_id, details_json FROM matches
             WHERE account_id = ?1 AND details_json IS NOT NULL",
        )?;
        let rows = stmt.query_map(params![id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut players: HashMap<String, Vec<ArchivedPlayer>> = HashMap::new();
        for row in rows {
            let (match_id, json) = row?;
            let details: slim::Details = match serde_json::from_str(&json) {
                Ok(details) => details,
                Err(e) => {
                    warn!(%match_id, error = %e, "подробности игры в архиве повреждены — пропускаем");
                    continue;
                }
            };
            let mut list = Vec::new();
            let teams_known = details.teams_known();
            for team in details.teams {
                let ally = teams_known && team.players.iter().any(|p| p.is_me);
                for player in team.players.into_iter().filter(|p| !p.is_me) {
                    list.push(ArchivedPlayer {
                        riot_id: player.riot_id.and_then(|id| {
                            Some(RiotId { game_name: id.game_name?, tag_line: id.tag_line.unwrap_or_default() })
                        }),
                        champion: player.stats.champion,
                        ally,
                    });
                }
            }
            if !list.is_empty() {
                players.insert(match_id, list);
            }
        }
        Ok(players)
    }

    /// Прошлые игры с игроками `players` из архивов всех аккаунтов — для пометки «уже
    /// встречались» на вкладке «Лобби». Ищем по Riot ID: в подробностях игр он есть у всех
    /// десяти игроков, а PUUID — нет. Регистр не важен. Ремейки не берём, старые записи
    /// Арены (см. [`teams_known`]) — тоже: «вместе» это было или «против», в них не видно.
    /// Игры, начатые раньше `since` (unix-время), тоже не берём.
    pub fn meetings(&self, players: &[RiotId], since: i64) -> AppResult<Vec<(RiotId, Meeting)>> {
        // Грубый отбор по тегу — в SQL (lower() в SQLite понимает только латиницу, поэтому
        // и здесь to_ascii_lowercase), точное сравнение имени и тега — уже здесь, в Rust.
        let mut tags: Vec<String> = players.iter().map(|p| p.tag_line.to_ascii_lowercase()).collect();
        tags.sort();
        tags.dedup();
        if tags.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders: Vec<String> = (1..=tags.len()).map(|i| format!("?{i}")).collect();
        // json_each разворачивает массив JSON в строки: каждая команда, потом каждый игрок.
        // Своя команда в архиве всегда первая (key = 0).
        let sql = format!(
            "SELECT m.match_id, m.played_at, a.game_name, a.tag_line, t.key,
                    m.account_id, m.summary_json,
                    json_extract(t.value, '$.win'),
                    json_extract(p.value, '$.riot_id.game_name'),
                    json_extract(p.value, '$.riot_id.tag_line'),
                    json_extract(p.value, '$.stats.champion'),
                    json_extract(m.details_json, '$.queue_id'),
                    json_array_length(m.details_json, '$.teams')
             FROM matches m
             JOIN accounts a ON a.id = m.account_id,
                  json_each(m.details_json, '$.teams') t,
                  json_each(t.value, '$.players') p
             WHERE m.details_json IS NOT NULL
               AND a.friend = 0
               AND json_extract(m.details_json, '$.remake') = 0
               AND json_extract(p.value, '$.is_me') = 0
               AND m.played_at >= {since}
               AND lower(json_extract(p.value, '$.riot_id.tag_line')) IN ({})",
            placeholders.join(", ")
        );
        let wanted: Vec<(String, &RiotId)> = players.iter().map(|p| (p.to_string().to_lowercase(), p)).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(tags.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                format!("{}#{}", r.get::<_, String>(2)?, r.get::<_, String>(3)?),
                r.get::<_, i64>(4)?,
                r.get::<_, AccountId>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<bool>>(7)?.unwrap_or(false),
                r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                r.get::<_, Option<String>>(10)?.unwrap_or_default(),
                teams_known(r.get::<_, Option<i32>>(11)?.unwrap_or(0), r.get::<_, i64>(12)? as usize),
            ))
        })?;
        let mut found = Vec::new();
        for row in rows {
            let (match_id, played_at, account, team, account_id, summary_json, team_win, name, tag, champion, teams_known) = row?;
            if !teams_known {
                continue;
            }
            let key = format!("{name}#{tag}").to_lowercase();
            let Some((_, player)) = wanted.iter().find(|(k, _)| *k == key) else {
                continue;
            };
            let same_team = team == 0;
            // Разбираем только у нужных игроков — их строк немного.
            let summary: Option<MatchSummary> = serde_json::from_str(&summary_json).ok();
            found.push((
                (*player).clone(),
                Meeting {
                    match_id,
                    played_at,
                    account_id,
                    account,
                    same_team,
                    // В Арене побеждает сразу несколько команд — итог берём из записи игры.
                    won: summary.as_ref().map_or(team_win == same_team, |s| s.win),
                    champion,
                    summary,
                },
            ));
        }
        Ok(found)
    }

    // ----- Настройки (только несекретные!) ----------------------------------

    pub fn setting(&self, key: &str) -> AppResult<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_setting(&mut self, key: &str, value: &str) -> AppResult<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }

    pub fn delete_setting(&mut self, key: &str) -> AppResult<()> {
        self.conn.execute("DELETE FROM settings WHERE key = ?1", [key])?;
        Ok(())
    }

    /// Все настройки, ключ которых начинается с `prefix` («inventory_» → инвентари всех
    /// аккаунтов). LIKE не подходит: «_» в нём — любой символ.
    pub fn settings_with_prefix(&self, prefix: &str) -> AppResult<Vec<(String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM settings WHERE substr(key, 1, length(?1)) = ?1 ORDER BY key")?;
        let rows = stmt
            .query_map([prefix], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    // ----- Вспомогательное --------------------------------------------------

    /// Нет ли уже такого Riot ID в этом регионе (без учёта регистра).
    fn ensure_unique(
        &self,
        riot_id: &RiotId,
        region: Region,
        except: Option<AccountId>,
    ) -> AppResult<()> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, game_name, tag_line FROM accounts WHERE region = ?1")?;
        let rows = stmt.query_map([region.label()], |r| {
            Ok((r.get::<_, AccountId>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?;
        for row in rows {
            let (id, game_name, tag_line) = row?;
            if Some(id) != except && same_riot_id(&RiotId { game_name, tag_line }, riot_id) {
                return Err(AppError::DuplicateAccount);
            }
        }
        Ok(())
    }
}

fn account_from_row(row: &Row<'_>) -> AppResult<Account> {
    let region: String = row.get("region")?;
    let tags: String = row.get("tags")?;

    // LEFT JOIN: если кэша нет, все его столбцы — NULL, поэтому читаем как Option.
    let cache = match row.get::<_, Option<i64>>("fetched_at")? {
        None => None,
        Some(fetched_at) => {
            let ranked_json: String = row.get("ranked_json")?;
            // Игры — не главное: испорченный JSON — как будто их ещё не загружали.
            let matches = row
                .get::<_, Option<String>>("matches_json")?
                .and_then(|json| match serde_json::from_str::<Vec<MatchSummary>>(&json) {
                    Ok(matches) => Some(matches),
                    Err(e) => {
                        warn!(error = %e, "кэш последних игр повреждён — игнорируем");
                        None
                    }
                });
            match serde_json::from_str::<RankedQueues>(&ranked_json) {
                Ok(ranked) => Some(CachedProfile {
                    profile_icon_id: row.get("profile_icon_id")?,
                    summoner_level: row.get("summoner_level")?,
                    ranked,
                    matches,
                    fetched_at,
                }),
                Err(e) => {
                    warn!(error = %e, "кэш рангов повреждён — игнорируем, обновится при следующем запросе");
                    None
                }
            }
        }
    };

    Ok(Account {
        id: row.get("id")?,
        riot_id: RiotId {
            game_name: row.get("game_name")?,
            tag_line: row.get("tag_line")?,
        },
        region: region.parse()?,
        puuid: row.get("puuid")?,
        lcu_puuid: row.get("lcu_puuid")?,
        note: row.get("note")?,
        tags: serde_json::from_str(&tags).unwrap_or_default(),
        secret_ref: row.get("secret_ref")?,
        has_login: row.get("has_login")?,
        has_password: row.get("has_password")?,
        created_at: row.get("created_at")?,
        friend: row.get("friend")?,
        // Испорченная запись — как будто о бане не знаем.
        ban: row
            .get::<_, Option<String>>("ban_json")?
            .and_then(|json| serde_json::from_str(&json).ok()),
        cache,
        history: Vec::new(), // заполняют list_accounts / get_account
        archived_games: row.get::<_, i64>("archived_games")? as usize,
        ranked_games: Vec::new(), // заполняют list_accounts / get_account
    })
}

/// Игра — в архив (или обновить запись, если показателей стало больше).
fn archive_summary(conn: &Connection, id: AccountId, game: &MatchSummary) -> AppResult<()> {
    conn.execute(
        "INSERT INTO matches (account_id, match_id, played_at, summary_json) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(account_id, match_id) DO UPDATE SET
             played_at    = excluded.played_at,
             -- Роль из старой записи остаётся, если в новой её нет (её иногда знаем только мы:
             -- запомнили во время игры) или если она уже сверена с подробностями игры.
             summary_json = CASE
                 WHEN COALESCE(json_extract(matches.summary_json, '$.position'), '') <> ''
                  AND (COALESCE(json_extract(excluded.summary_json, '$.position'), '') = ''
                       OR matches.details_json IS NOT NULL)
                 THEN json_set(excluded.summary_json, '$.position', json_extract(matches.summary_json, '$.position'))
                 ELSE excluded.summary_json
             END",
        params![id, game.id, game.played_at, to_json(game)?],
    )?;
    Ok(())
}

/// Подробности игры — к её записи в архиве (если записи нет, ничего не делаем). Своя роль
/// в них точнее, чем в списке игр, поэтому она идёт и в итог игры.
fn archive_details(conn: &Connection, id: AccountId, details: &MatchDetails) -> AppResult<()> {
    conn.execute(
        "UPDATE matches
         SET details_json = ?3,
             summary_json = CASE WHEN ?4 IS NULL THEN summary_json ELSE json_set(summary_json, '$.position', ?4) END
         WHERE account_id = ?1 AND match_id = ?2",
        params![id, details.id, to_json(details)?, own_role(details)],
    )?;
    Ok(())
}

/// Своя роль по подробностям игры. Только там, где роли раздаёт подбор игроков: в остальных
/// режимах клиент League её угадывает.
fn own_role(details: &MatchDetails) -> Option<&str> {
    let me = details.me().filter(|_| has_assigned_roles(details.queue_id))?;
    Some(me.stats.position.as_str()).filter(|role| !role.is_empty())
}

/// Эти игры в том виде, в каком они лежат в архиве.
fn as_archived(conn: &Connection, id: AccountId, games: &[MatchSummary]) -> AppResult<Vec<MatchSummary>> {
    let mut stmt = conn.prepare("SELECT summary_json FROM matches WHERE account_id = ?1 AND match_id = ?2")?;
    games
        .iter()
        .map(|game| {
            let saved: Option<String> = stmt.query_row(params![id, game.id], |r| r.get(0)).optional()?;
            Ok(saved.and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_else(|| game.clone()))
        })
        .collect()
}

/// Последняя записанная точка истории очереди (только ранг).
fn last_point(conn: &Connection, id: AccountId, queue: Queue) -> AppResult<Option<RankedStats>> {
    let row = conn
        .query_row(
            "SELECT queue, tier, division, lp, wins, losses, taken_at FROM rank_history
             WHERE account_id = ?1 AND queue = ?2
             ORDER BY taken_at DESC, id DESC LIMIT 1",
            params![id, queue.key()],
            |row| Ok(point_from_row(row)),
        )
        .optional()?;
    // row: Option<AppResult<Option<RankPoint>>> → transpose → AppResult<Option<Option<..>>>.
    Ok(row.transpose()?.flatten().map(|point| point.stats))
}

fn insert_point(
    conn: &Connection,
    id: AccountId,
    queue: Queue,
    stats: &RankedStats,
    taken_at: i64,
) -> AppResult<()> {
    conn.execute(
        "INSERT INTO rank_history (account_id, queue, tier, division, lp, wins, losses, taken_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            id,
            queue.key(),
            stats.tier.api_name(),
            stats.division.roman(),
            stats.lp,
            stats.wins,
            stats.losses,
            taken_at
        ],
    )?;
    Ok(())
}

/// Строка `rank_history` → точка. `Ok(None)` — незнакомые очередь, тир или дивизион.
fn point_from_row(row: &Row<'_>) -> AppResult<Option<RankPoint>> {
    let queue: String = row.get("queue")?;
    let tier: String = row.get("tier")?;
    let division: String = row.get("division")?;
    // Блок с `?` внутри замыкания-«try»: любой None → весь результат None.
    let parsed = (|| Some((Queue::from_key(&queue)?, Tier::from_api(&tier)?, Division::from_api(&division)?)))();
    let Some((queue, tier, division)) = parsed else {
        return Ok(None);
    };
    Ok(Some(RankPoint {
        queue,
        taken_at: row.get("taken_at")?,
        stats: RankedStats {
            tier,
            division,
            lp: row.get("lp")?,
            wins: row.get("wins")?,
            losses: row.get("losses")?,
        },
    }))
}

/// Riot ID сравниваем без учёта регистра (to_lowercase понимает и кириллицу).
pub(crate) fn same_riot_id(a: &RiotId, b: &RiotId) -> bool {
    a.game_name.to_lowercase() == b.game_name.to_lowercase()
        && a.tag_line.to_lowercase() == b.tag_line.to_lowercase()
}

/// Теги: обрезаем пробелы, выкидываем пустые и повторы (без учёта регистра), порядок сохраняем.
pub fn normalize_tags(tags: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tag in tags {
        let tag = tag.trim();
        let duplicate = out.iter().any(|t| t.to_lowercase() == tag.to_lowercase());
        if !tag.is_empty() && !duplicate {
            out.push(tag.to_string());
        }
    }
    out
}

/// Значение → JSON-строка для столбца. `T: Serialize` — любой тип, который serde умеет записать.
fn to_json<T: serde::Serialize>(value: &T) -> AppResult<String> {
    serde_json::to_string(value).map_err(|e| AppError::Database(e.to_string()))
}

fn tags_json(tags: &[String]) -> String {
    serde_json::to_string(&normalize_tags(tags)).expect("Vec<String> всегда сериализуется в JSON")
}

/// Текущее unix-время в секундах.
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Облегчённые копии `MatchDetails` только с полями, нужными [`Db::archived_players`]:
/// serde пропускает остальное (предметы, урон, золото…), не создавая для него строк и
/// векторов. Всё с `default` — старые записи архива без какого-то поля тоже читаются.
mod slim {
    use serde::Deserialize;

    #[derive(Deserialize)]
    pub struct Details {
        #[serde(default)]
        pub queue_id: i32,
        #[serde(default)]
        pub teams: Vec<Team>,
    }

    impl Details {
        /// См. [`crate::riot::models::teams_known`].
        pub fn teams_known(&self) -> bool {
            crate::riot::models::teams_known(self.queue_id, self.teams.len())
        }
    }

    #[derive(Deserialize)]
    pub struct Team {
        #[serde(default)]
        pub players: Vec<Player>,
    }

    #[derive(Deserialize)]
    pub struct Player {
        #[serde(default)]
        pub riot_id: Option<Id>,
        #[serde(default)]
        pub is_me: bool,
        #[serde(default)]
        pub stats: Stats,
    }

    #[derive(Deserialize)]
    pub struct Id {
        pub game_name: Option<String>,
        pub tag_line: Option<String>,
    }

    #[derive(Deserialize, Default)]
    pub struct Stats {
        #[serde(default)]
        pub champion: String,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riot::{Division, RankedStats, Tier};

    fn input(id: &str, region: Region) -> AccountInput {
        AccountInput {
            riot_id: RiotId::parse(id).unwrap(),
            region,
            note: "  заметка  ".into(),
            tags: vec!["main".into(), " Main ".into(), "".into(), "смурф".into()],
            friend: false,
        }
    }

    fn snapshot(puuid: &str, riot_id: &str) -> AccountSnapshot {
        AccountSnapshot {
            source: DataSource::RiotApi,
            puuid: puuid.into(),
            riot_id: RiotId::parse(riot_id).unwrap(),
            region: Region::Euw,
            profile_icon_id: 588,
            summoner_level: 321,
            ranked: RankedQueues {
                solo: Some(RankedStats {
                    tier: Tier::Gold,
                    division: Division::Two,
                    lp: 45,
                    wins: 30,
                    losses: Some(25),
                }),
                flex: None,
            },
            matches: Some(vec![game("EUW1_2", true), game("EUW1_1", false)]),
            details: vec![],
        }
    }

    fn game(id: &str, win: bool) -> MatchSummary {
        // «EUW1_7» → сыграна в 1007: чем больше номер, тем новее.
        let number: i64 = id.rsplit('_').next().and_then(|n| n.parse().ok()).unwrap_or(0);
        MatchSummary {
            id: id.into(),
            win,
            remake: false,
            queue_id: 420,
            played_at: 1000 + number,
            duration_secs: 1800,
            stats_version: crate::riot::models::MATCH_STATS_VERSION,
            me: crate::riot::PlayerStats {
                champion_id: 42,
                champion: "Корки".into(),
                kills: 1,
                deaths: 2,
                assists: 3,
                ..Default::default()
            },
        }
    }

    #[test]
    fn ban_is_kept_until_the_account_becomes_another_player() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        assert_eq!(a.ban, None);
        let ban = Ban { until: Some(2000), reason: "R".into(), checked_at: 1000, manual: true };
        db.set_ban(a.id, Some(&ban)).unwrap();
        db.save_snapshot(a.id, &snapshot("p", "Name#EUW"), 1).unwrap();
        assert_eq!(db.list_accounts().unwrap()[0].ban, Some(ban.clone()), "обновление бан не трогает");

        let renamed = input("New#EUW", Region::Euw);
        assert_eq!(db.update_account(a.id, &renamed, true).unwrap().ban, Some(ban.clone()), "сменил ник");
        assert_eq!(db.update_account(a.id, &input("Other#EUW", Region::Euw), false).unwrap().ban, None);

        db.set_ban(a.id, Some(&ban)).unwrap();
        db.set_ban(a.id, None).unwrap();
        assert_eq!(db.get_account(a.id).unwrap().ban, None);
    }

    #[test]
    fn penalties_are_kept_until_the_account_becomes_another_player() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        assert_eq!(db.penalties(a.id).unwrap(), []);
        let list = vec![Penalty { id: "7".into(), kind: "CHAT".into(), saved_at: 5, ..Penalty::default() }];
        db.set_penalties(a.id, &list).unwrap();
        db.save_snapshot(a.id, &snapshot("p", "Name#EUW"), 1).unwrap();
        db.update_account(a.id, &input("New#EUW", Region::Euw), true).unwrap();
        assert_eq!(db.penalties(a.id).unwrap(), list, "сменил ник");
        db.update_account(a.id, &input("Other#EUW", Region::Euw), false).unwrap();
        assert_eq!(db.penalties(a.id).unwrap(), [], "другой игрок");
    }

    #[test]
    fn matches_are_cached_and_kept_when_not_loaded() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        db.save_snapshot(a.id, &snapshot("p", "Name#EUW"), 1).unwrap();
        let ids = |db: &Db| -> Vec<String> {
            let cache = db.get_account(a.id).unwrap().cache.unwrap();
            cache.matches.unwrap_or_default().into_iter().map(|m| m.id).collect()
        };
        assert_eq!(ids(&db), ["EUW1_2", "EUW1_1"]);

        // Игры не загрузились (None) — в кэше остаются прежние, ранги обновляются.
        let mut no_games = snapshot("p", "Name#EUW");
        no_games.matches = None;
        no_games.summoner_level = 400;
        db.save_snapshot(a.id, &no_games, 2).unwrap();
        assert_eq!(ids(&db), ["EUW1_2", "EUW1_1"]);
        assert_eq!(db.get_account(a.id).unwrap().cache.unwrap().summoner_level, 400);

        // Загрузились (пусть и пустой список) — заменяют прежние.
        no_games.matches = Some(vec![]);
        db.save_snapshot(a.id, &no_games, 3).unwrap();
        assert_eq!(db.get_account(a.id).unwrap().cache.unwrap().matches, Some(vec![]), "игр нет — но загружены");
    }

    /// Аккаунт добавили посреди игры: счёт сессии продолжается, а не начинается заново.
    #[test]
    fn added_history_continues_the_session() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        let now = unix_now();
        let fresh = snapshot("p", "Name#EUW");
        let after = fresh.ranked.solo.clone().unwrap();
        let before = RankedStats { lp: after.lp - 19, wins: after.wins - 1, ..after.clone() };
        let points = [(now - 3000, before), (now - 100, after)]
            .map(|(taken_at, stats)| history::RankPoint { queue: Queue::Solo, taken_at, stats });
        db.add_history(a.id, &points).unwrap();
        db.save_snapshot(a.id, &fresh, now).unwrap();
        let saved = db.get_account(a.id).unwrap();
        assert_eq!(saved.history, points, "тот же ранг второй раз не записан");
        let session = saved.session(now).unwrap();
        assert_eq!((session.wins(), session.queues[0].lp), (1, Some(19)));
    }

    #[test]
    fn rank_history_records_only_changes() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        let now = unix_now();
        db.save_snapshot(a.id, &snapshot("p", "Name#EUW"), now - 100).unwrap();
        db.save_snapshot(a.id, &snapshot("p", "Name#EUW"), now - 90).unwrap(); // ранг тот же

        let mut won = snapshot("p", "Name#EUW");
        if let Some(solo) = won.ranked.solo.as_mut() {
            solo.lp = 64;
            solo.wins = 31;
        }
        db.save_snapshot(a.id, &won, now - 50).unwrap();
        // Те же данные, но поражения скрыты (клиент League) — это не изменение.
        won.ranked.hide_losses();
        db.save_snapshot(a.id, &won, now - 40).unwrap();

        let points = |db: &Db| -> Vec<(i64, i32)> {
            let history = db.get_account(a.id).unwrap().history;
            assert!(history.iter().all(|p| p.queue == Queue::Solo), "Flex без ранга — точек нет");
            history.iter().map(|p| (p.taken_at, p.stats.lp)).collect()
        };
        assert_eq!(points(&db), [(now - 100, 45), (now - 50, 64)]);
        assert_eq!(db.list_accounts().unwrap()[0].history, db.get_account(a.id).unwrap().history);

        // Из давней истории загружается только последняя точка — начало периода.
        let old = RankedStats {
            tier: Tier::Silver,
            division: Division::One,
            lp: 10,
            wins: 1,
            losses: None,
        };
        insert_point(&db.conn, a.id, Queue::Solo, &old, now - 300 * DAY).unwrap();
        insert_point(&db.conn, a.id, Queue::Solo, &old, now - 200 * DAY).unwrap();
        assert_eq!(points(&db), [(now - 200 * DAY, 10), (now - 100, 45), (now - 50, 64)]);

        // Тот же игрок сменил ник: история остаётся.
        let renamed = db.update_account(a.id, &input("Renamed#EUW", Region::Euw), true).unwrap();
        assert_eq!(renamed.riot_id.to_string(), "Renamed#EUW");
        assert_eq!(renamed.puuid.as_deref(), Some("p"));
        assert_eq!(renamed.history.len(), 3);
        assert!(renamed.archived_games > 0 && renamed.cache.is_some());

        // Другой Riot ID — другой аккаунт: история стирается.
        db.update_account(a.id, &input("Other#EUW", Region::Euw), false).unwrap();
        let other = db.get_account(a.id).unwrap();
        assert!(other.history.is_empty() && other.puuid.is_none());
        assert_eq!(other.archived_games, 0);
    }

    /// Подробности игры для архива (одна команда, один игрок — для проверки хватит).
    fn details(id: &str) -> MatchDetails {
        MatchDetails {
            id: id.into(),
            queue_id: 420,
            played_at: 1000,
            duration_secs: 1800,
            remake: false,
            version: crate::riot::models::MATCH_DETAILS_VERSION,
            teams: vec![crate::riot::TeamDetails {
                win: true,
                towers: 9,
                dragons: 3,
                barons: 1,
                players: vec![crate::riot::PlayerLine {
                    riot_id: RiotId::parse("Name#EUW").ok(),
                    is_me: true,
                    stats: game(id, true).me,
                }],
            }],
        }
    }

    /// «Уже встречались»: игрок ищется по Riot ID в архивах всех аккаунтов, без учёта
    /// регистра; своя команда — первая; ремейки и сам владелец архива не считаются.
    #[test]
    fn meetings_are_found_in_every_archive() {
        let mut db = Db::open_in_memory().unwrap();
        let main = db.insert_account(&input("Main#EUW", Region::Euw)).unwrap();
        let alt = db.insert_account(&input("Alt#EUW", Region::Euw)).unwrap();
        let line = |name: &str, is_me: bool, champion: &str| crate::riot::PlayerLine {
            riot_id: RiotId::parse(name).ok(),
            is_me,
            stats: crate::riot::PlayerStats {
                champion: champion.into(),
                ..Default::default()
            },
        };
        let team = |win: bool, players| crate::riot::TeamDetails {
            win,
            towers: 0,
            dragons: 0,
            barons: 0,
            players,
        };
        let save = |db: &mut Db, account: AccountId, owner: &str, id: &str, remake: bool, ours_won: bool, pal: &str, foe: &str| {
            let mut snap = snapshot(&format!("p{account}"), owner);
            snap.matches = Some(vec![game(id, ours_won)]);
            db.save_snapshot(account, &snap, 1).unwrap();
            let details = MatchDetails {
                remake,
                teams: vec![
                    team(ours_won, vec![line(owner, true, "Корки"), line(pal, false, "Ари")]),
                    team(!ours_won, vec![line(foe, false, "Зед")]),
                ],
                ..details(id)
            };
            db.save_details(account, &details).unwrap();
        };
        save(&mut db, main.id, "Main#EUW", "EUW1_1", false, true, "Pal#EUW", "Foe#EUW");
        save(&mut db, main.id, "Main#EUW", "EUW1_2", true, true, "Pal#EUW", "Foe#EUW"); // ремейк
        save(&mut db, alt.id, "Alt#EUW", "EUW1_3", false, false, "Other#EUW", "pal#euw");

        let pal = RiotId::parse("PAL#euw").unwrap();
        let mut found = db.meetings(&[pal.clone(), RiotId::parse("Nobody#EUW").unwrap()], 0).unwrap();
        found.sort_by_key(|(_, m)| m.played_at);
        let seen: Vec<_> = found
            .iter()
            .map(|(who, m)| (who.clone(), m.match_id.as_str(), m.account.as_str(), m.same_team, m.won, m.champion.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                (pal.clone(), "EUW1_1", "Main#EUW", true, true, "Ари"),
                // На втором аккаунте он был против нас, и мы проиграли.
                (pal.clone(), "EUW1_3", "Alt#EUW", false, false, "Зед"),
            ]
        );
        // Старые игры не берём; начатая ровно на границе ещё подходит.
        let newest = found.last().unwrap().1.played_at;
        assert!(db.meetings(std::slice::from_ref(&pal), newest + 1).unwrap().is_empty());
        assert!(!db.meetings(std::slice::from_ref(&pal), newest).unwrap().is_empty());
        // Владелец архива сам себе не «встреча».
        assert!(db.meetings(&[RiotId::parse("Main#EUW").unwrap()], 0).unwrap().is_empty());
        assert!(db.meetings(&[], 0).unwrap().is_empty());

        // Игры друзей — не наши встречи.
        let friend = db.insert_account(&AccountInput { friend: true, ..input("Friend#EUW", Region::Euw) }).unwrap();
        assert!(friend.friend);
        save(&mut db, friend.id, "Friend#EUW", "EUW1_4", false, true, "Pal#EUW", "Foe#EUW");
        assert_eq!(db.meetings(std::slice::from_ref(&pal), 0).unwrap().len(), 2);
    }

    /// Друг остаётся другом после правки, а свой аккаунт можно перенести в друзья.
    #[test]
    fn friend_flag_is_stored() {
        let mut db = Db::open_in_memory().unwrap();
        let own = db.insert_account(&input("Own#EUW", Region::Euw)).unwrap();
        assert!(!own.friend);
        let moved = db.update_account(own.id, &AccountInput { friend: true, ..input("Own#EUW", Region::Euw) }, false).unwrap();
        assert!(moved.friend);
        assert!(db.list_accounts().unwrap()[0].friend);
    }

    /// Игроки игры: все, кроме самого аккаунта; своя команда — по отметке is_me (даже
    /// если она записана не первой); скрытые имена — `None`; игры других аккаунтов не попадают.
    #[test]
    fn archived_players_mark_allies() {
        let mut db = Db::open_in_memory().unwrap();
        let main = db.insert_account(&input("Main#EUW", Region::Euw)).unwrap();
        let alt = db.insert_account(&input("Alt#EUW", Region::Euw)).unwrap();
        let line = |name: Option<&str>, is_me: bool| crate::riot::PlayerLine {
            riot_id: name.and_then(|n| RiotId::parse(n).ok()),
            is_me,
            stats: crate::riot::PlayerStats {
                champion: format!("чемпион {}", name.unwrap_or("?")),
                ..Default::default()
            },
        };
        let team = |players| crate::riot::TeamDetails {
            win: true,
            towers: 0,
            dragons: 0,
            barons: 0,
            players,
        };
        let save = |db: &mut Db, account: AccountId, owner: &str, id: &str, teams| {
            let mut snap = snapshot(&format!("p{account}"), owner);
            snap.matches = Some(vec![game(id, true)]);
            db.save_snapshot(account, &snap, 1).unwrap();
            db.save_details(account, &MatchDetails { teams, ..details(id) }).unwrap();
        };
        save(
            &mut db,
            main.id,
            "Main#EUW",
            "EUW1_1",
            vec![
                team(vec![line(Some("Main#EUW"), true), line(Some("Pal#EUW"), false), line(None, false)]),
                team(vec![line(Some("Foe#EUW"), false)]),
            ],
        );
        // Своя команда записана второй.
        save(
            &mut db,
            main.id,
            "Main#EUW",
            "EUW1_2",
            vec![
                team(vec![line(Some("Foe#EUW"), false)]),
                team(vec![line(Some("Pal#EUW"), false), line(Some("Main#EUW"), true)]),
            ],
        );
        save(&mut db, alt.id, "Alt#EUW", "EUW1_3", vec![team(vec![line(Some("Alt#EUW"), true), line(Some("Other#EUW"), false)])]);

        let found = db.archived_players(main.id).unwrap();
        let player = |name: Option<&str>, ally: bool| ArchivedPlayer {
            riot_id: name.map(|n| RiotId::parse(n).unwrap()),
            champion: format!("чемпион {}", name.unwrap_or("?")),
            ally,
        };
        let sorted = |id: &str| {
            let mut list = found[id].clone();
            list.sort_by_key(|p| p.riot_id.as_ref().map(ToString::to_string));
            list
        };
        assert_eq!(found.len(), 2);
        assert_eq!(
            sorted("EUW1_1"),
            [player(None, true), player(Some("Foe#EUW"), false), player(Some("Pal#EUW"), true)]
        );
        assert_eq!(sorted("EUW1_2"), [player(Some("Foe#EUW"), false), player(Some("Pal#EUW"), true)]);
        assert!(db.archived_players(12345).unwrap().is_empty());
    }

    /// Игра Арены аккаунта `owner`: маленькие команды (победа, игроки), своя — первой.
    fn arena(id: &str, teams: &[(bool, &[&str])]) -> MatchDetails {
        let team = |(win, names): &(bool, &[&str])| crate::riot::TeamDetails {
            win: *win,
            towers: 0,
            dragons: 0,
            barons: 0,
            players: names
                .iter()
                .map(|name| crate::riot::PlayerLine {
                    riot_id: RiotId::parse(&format!("{name}#EUW")).ok(),
                    is_me: *name == "Main",
                    stats: crate::riot::PlayerStats::default(),
                })
                .collect(),
        };
        MatchDetails { queue_id: 1700, teams: teams.iter().map(team).collect(), ..details(id) }
    }

    /// Арена: союзники — только своя маленькая команда. В старых записях вместо команд —
    /// половины таблицы: кто там союзник, неизвестно, поэтому союзников и «встреч» нет, а
    /// загрузка истории берёт такую игру заново.
    #[test]
    fn arena_allies_come_only_from_the_small_team() {
        let mut db = Db::open_in_memory().unwrap();
        let main = db.insert_account(&input("Main#EUW", Region::Euw)).unwrap();
        let old = arena("EUW1_1", &[(false, &["Main", "Pal", "Foe"]), (true, &["Top"])]);
        let new = arena("EUW1_2", &[(false, &["Main", "Pal"]), (true, &["Top"]), (false, &["Foe"])]);
        for details in [&old, &new] {
            let summary = MatchSummary { queue_id: 1700, ..game(&details.id, false) };
            db.archive_game(main.id, &summary, details).unwrap();
        }

        let allies = |id: &str| -> Vec<String> {
            let players = &db.archived_players(main.id).unwrap()[id];
            assert_eq!(players.len(), 3, "искать по нику можно всех");
            players.iter().filter(|p| p.ally).map(|p| p.riot_id.as_ref().unwrap().game_name.clone()).collect()
        };
        assert_eq!(allies("EUW1_1"), Vec::<String>::new());
        assert_eq!(allies("EUW1_2"), ["Pal"]);

        // Проиграли и мы, и «Foe» — но это не наша победа.
        let seen = |name: &str| -> Vec<(String, bool, bool)> {
            let player = RiotId::parse(&format!("{name}#EUW")).unwrap();
            db.meetings(&[player], 0).unwrap().into_iter().map(|(_, m)| (m.match_id, m.same_team, m.won)).collect()
        };
        assert_eq!(seen("Pal"), [("EUW1_2".to_string(), true, false)]);
        assert_eq!(seen("Foe"), [("EUW1_2".to_string(), false, false)]);

        assert_eq!(db.matches_with_details(main.id).unwrap(), HashSet::from(["EUW1_2".to_string()]));
    }

    /// Старая игра из загрузки истории ложится в архив сразу с подробностями;
    /// игры без подробностей в «уже загруженные» не попадают.
    #[test]
    fn archive_game_saves_summary_and_details() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        let mut snap = snapshot("p1", "Name#EUW");
        snap.matches = Some(vec![game("EUW1_9", true)]);
        db.save_snapshot(a.id, &snap, 1).unwrap();

        db.archive_game(a.id, &game("EUW1_1", false), &details("EUW1_1")).unwrap();

        let ids: Vec<String> = db.archived_matches(a.id, None).unwrap().into_iter().map(|g| g.id).collect();
        assert_eq!(ids, ["EUW1_9", "EUW1_1"]);
        assert_eq!(db.archived_details(a.id, "EUW1_1").unwrap(), Some(details("EUW1_1")));
        assert_eq!(db.matches_with_details(a.id).unwrap(), HashSet::from(["EUW1_1".to_string()]));
    }

    #[test]
    fn settings_by_prefix_and_inventory_cleanup() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        db.set_setting(&format!("inventory_{}", a.id), "{}").unwrap();
        db.set_setting("inventoryXlike", "не подходит: после inventory нет «_»").unwrap();
        db.set_setting("sort", "rank").unwrap();
        let keys: Vec<String> = db.settings_with_prefix("inventory_").unwrap().into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, [format!("inventory_{}", a.id)]);
        db.delete_account(a.id).unwrap();
        assert!(db.settings_with_prefix("inventory_").unwrap().is_empty(), "инвентарь удаляется вместе с аккаунтом");
    }

    /// Позиция, которую узнали во время игры, не стирается, когда клиент потом
    /// присылает ту же игру без позиции.
    #[test]
    fn archive_keeps_a_known_position() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        let mut with_position = game("EUW1_1", true);
        with_position.me.position = "middle".into();
        let mut snap = snapshot("p", "Name#EUW");
        snap.matches = Some(vec![with_position]);
        db.save_snapshot(a.id, &snap, 1).unwrap();
        snap.matches = Some(vec![game("EUW1_1", false)]);
        db.save_snapshot(a.id, &snap, 2).unwrap();
        let saved = &db.archived_matches(a.id, None).unwrap()[0];
        assert_eq!(saved.me.position, "middle");
        assert!(!saved.win, "остальное обновилось");
        assert_eq!(db.get_account(a.id).unwrap().cache.unwrap().matches.unwrap()[0].me.position, "middle", "и в кэше");
    }

    /// Команда из пяти игроков с такими ролями. Первым стоит игрок `me`.
    fn five(id: &str, roles: [&str; 5], me: usize) -> MatchDetails {
        let mut details = details(id);
        let line = details.teams[0].players[0].clone();
        details.teams[0].players = roles
            .iter()
            .enumerate()
            .map(|(i, role)| {
                let stats = crate::riot::PlayerStats { position: role.to_string(), ..line.stats.clone() };
                crate::riot::PlayerLine { is_me: i == me, stats, ..line.clone() }
            })
            .collect();
        details
    }

    fn with_position(game: MatchSummary, position: &str) -> MatchSummary {
        MatchSummary { me: crate::riot::PlayerStats { position: position.into(), ..game.me.clone() }, ..game }
    }

    /// Роль из подробностей точнее догадки клиента: она попадает в итог игры и там остаётся.
    #[test]
    fn role_from_details_wins() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        let mut snap = snapshot("p", "Name#EUW");
        snap.matches = Some(vec![with_position(game("EUW1_1", true), "jungle")]);
        let position = |db: &Db| {
            let archived = db.archived_matches(a.id, None).unwrap()[0].me.position.clone();
            let cached = db.get_account(a.id).unwrap().cache.unwrap().matches.unwrap()[0].me.position.clone();
            (archived, cached)
        };
        db.save_snapshot(a.id, &snap, 1).unwrap();
        assert_eq!(position(&db).0, "jungle");
        db.save_details(a.id, &five("EUW1_1", crate::riot::models::TEAM_ROLES, 3)).unwrap();
        assert_eq!(position(&db).0, "bottom");
        db.save_snapshot(a.id, &snap, 2).unwrap();
        assert_eq!(position(&db), ("bottom".into(), "bottom".into()), "догадка клиента роль не портит");
    }

    /// В кэше — только последние игры, а в архиве все.
    #[test]
    fn cache_holds_only_recent_games() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        let mut snap = snapshot("p", "Name#EUW");
        snap.matches = Some((1..=30).rev().map(|n| game(&format!("EUW1_{n}"), true)).collect());
        db.save_snapshot(a.id, &snap, 1).unwrap();
        let account = db.get_account(a.id).unwrap();
        assert_eq!((account.cache.unwrap().matches.unwrap().len(), account.archived_games), (FETCH_MATCHES, 30));
    }

    /// Старые записи: роли — по местам в команде, пустые имена чемпионов — из списка. Второй
    /// раз чинить уже нечего.
    #[test]
    fn old_games_are_repaired() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        let mut broken = five("EUW1_1", ["jungle", "jungle", "middle", "", "utility"], 0);
        broken.teams[0].players[1].stats.champion.clear();
        let aram = MatchSummary { queue_id: 450, ..with_position(game("EUW1_2", true), "middle") };
        let fine = with_position(game("EUW1_3", true), "top");
        // Пишем мимо save_details: прежние версии роль из подробностей в итог не переносили.
        let mut snap = snapshot("p", "Name#EUW");
        snap.matches = Some(vec![fine.clone(), aram, with_position(game("EUW1_1", true), "jungle")]);
        db.save_snapshot(a.id, &snap, 1).unwrap();
        let json = to_json(&broken).unwrap();
        db.conn.execute("UPDATE matches SET details_json = ?1 WHERE match_id = 'EUW1_1'", [json]).unwrap();

        let names = HashMap::from([(42, "Корки".to_string())]);
        let run = |db: &mut Db| {
            let (mut after, mut fixed) = (0, 0);
            while let (Some(last), n) = db.repair_games(after, 2, &names).unwrap() {
                (after, fixed) = (last, fixed + n);
            }
            db.repair_cached_games().unwrap();
            fixed
        };
        assert_eq!(run(&mut db), 2);
        assert_eq!(run(&mut db), 0);
        let details = db.archived_details(a.id, "EUW1_1").unwrap().unwrap();
        let lines: Vec<_> = details.teams[0].players.iter().map(|p| p.stats.position.as_str()).collect();
        assert_eq!(lines, crate::riot::models::TEAM_ROLES);
        assert_eq!(details.teams[0].players[1].stats.champion, "Корки");
        let roles = |games: Vec<MatchSummary>| games.into_iter().map(|g| g.me.position).collect::<Vec<_>>();
        assert_eq!(roles(db.archived_matches(a.id, None).unwrap()), ["top", "", "top"]);
        assert_eq!(roles(db.get_account(a.id).unwrap().cache.unwrap().matches.unwrap()), ["top", "", "top"]);
    }

    /// Ранговые игры (для сессии и оценки сгорания ранга): только 420 и 440, без ремейков
    /// и без давних игр, от старых к новым.
    #[test]
    fn ranked_games_come_from_the_archive() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        let now = unix_now();
        let played = |id: &str, queue_id: i32, days_ago: i64, remake: bool| MatchSummary {
            queue_id,
            remake,
            played_at: now - days_ago * DAY,
            ..game(id, true)
        };
        let mut snap = snapshot("p", "Name#EUW");
        snap.matches = Some(vec![
            played("EUW1_1", 420, 1, false),
            played("EUW1_2", 450, 2, false), // ARAM
            played("EUW1_3", 440, 3, false),
            played("EUW1_4", 420, 4, true), // ремейк
            played("EUW1_5", 420, 5, false),
            played("EUW1_6", 420, RANKED_GAMES_DAYS + 5, false), // слишком давно
        ]);
        db.save_snapshot(a.id, &snap, now).unwrap();
        let expected: Vec<RankedGame> = snap.matches.iter().flatten().rev().filter_map(RankedGame::from_summary).skip(1).collect();
        let started: Vec<_> = expected.iter().map(|g| (g.queue, g.started_at)).collect();
        assert_eq!(started, [(Queue::Solo, now - 5 * DAY), (Queue::Flex, now - 3 * DAY), (Queue::Solo, now - DAY)]);
        assert!(expected[0].win && expected[0].ended_at > expected[0].started_at);
        assert_eq!(db.get_account(a.id).unwrap().ranked_games, expected);
        assert_eq!(db.list_accounts().unwrap()[0].ranked_games, expected);
    }

    /// «Последние игры» на главном экране: пять новых без тренировок и своих игр.
    #[test]
    fn recent_games_skip_practice() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        let mut recent = |matches: Option<Vec<MatchSummary>>| {
            let mut snap = snapshot("p", "Name#EUW");
            snap.matches = matches;
            db.save_snapshot(a.id, &snap, 1).unwrap();
            let cache = db.get_account(a.id).unwrap().cache.unwrap();
            cache.recent_games().map(|games| games.iter().map(|g| g.id.clone()).collect::<Vec<_>>())
        };
        assert_eq!(recent(None), None, "ещё не загружались");
        let played = |n: usize, queue_id: i32| MatchSummary { queue_id, ..game(&format!("EUW1_{n}"), true) };
        assert_eq!(recent(Some(vec![played(9, 3140)])), Some(vec![]), "были только тренировки");
        // Новые первыми: 9 и 7 — тренировка и своя игра.
        let queues = [3140, 420, 3200, 450, 1700, 440, 420, 420];
        let games = queues.iter().enumerate().map(|(i, queue_id)| played(9 - i, *queue_id)).collect();
        let shown: Vec<String> = [8, 6, 5, 4, 3].iter().map(|n| format!("EUW1_{n}")).collect();
        assert_eq!(recent(Some(games)), Some(shown));
    }

    #[test]
    fn archive_keeps_every_game() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        // Первое обновление: игры 1–7 (больше, чем показывается на строке).
        let mut first = snapshot("p", "Name#EUW");
        first.matches = Some((1..=7).rev().map(|n| game(&format!("EUW1_{n}"), true)).collect());
        first.details = vec![details("EUW1_7")];
        db.save_snapshot(a.id, &first, 1).unwrap();
        // Второе: сервер отдаёт только последние — 6–9. Старые 1–5 из архива не пропадают.
        let mut second = snapshot("p", "Name#EUW");
        second.matches = Some((6..=9).rev().map(|n| game(&format!("EUW1_{n}"), false)).collect());
        db.save_snapshot(a.id, &second, 2).unwrap();

        let all = db.archived_matches(a.id, None).unwrap();
        let ids: Vec<&str> = all.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, ["EUW1_9", "EUW1_8", "EUW1_7", "EUW1_6", "EUW1_5", "EUW1_4", "EUW1_3", "EUW1_2", "EUW1_1"]);
        assert!(!all[2].win, "повторно пришедшая игра обновилась, а не задвоилась");
        assert_eq!(db.get_account(a.id).unwrap().archived_games, 9);
        assert_eq!(db.archived_matches(a.id, Some(2)).unwrap().len(), 2);

        // Подробности: пришли с первым обновлением только у 7-й, остальные — догружаются.
        assert_eq!(db.archived_details(a.id, "EUW1_7").unwrap(), Some(details("EUW1_7")));
        assert_eq!(db.archived_details(a.id, "EUW1_9").unwrap(), None);
        let missing = db.matches_without_details(a.id, 3).unwrap();
        assert_eq!(missing, ["EUW1_9", "EUW1_8", "EUW1_6"]);
        db.save_details(a.id, &details("EUW1_9")).unwrap();
        assert!(db.archived_details(a.id, "EUW1_9").unwrap().is_some());

        // Другой Riot ID — другой аккаунт: архив стирается.
        db.update_account(a.id, &input("Other#EUW", Region::Euw), false).unwrap();
        assert!(db.archived_matches(a.id, None).unwrap().is_empty());
    }

    #[test]
    fn games_from_old_cache_move_to_archive() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        db.save_snapshot(a.id, &snapshot("p", "Name#EUW"), 1).unwrap();
        // Как будто база старая: архив пуст, игры лежат только в кэше.
        db.conn.execute("DELETE FROM matches", []).unwrap();
        db.archive_cached_matches().unwrap();
        let ids: Vec<String> = db.archived_matches(a.id, None).unwrap().into_iter().map(|g| g.id).collect();
        assert_eq!(ids, ["EUW1_2", "EUW1_1"]);
    }

    #[test]
    fn migrations_set_schema_version() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.schema_version().unwrap(), MIGRATIONS.len() as i64);
    }

    #[test]
    fn insert_and_list() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Ёжик#RU1", Region::Ru)).unwrap();
        assert_eq!(a.riot_id.to_string(), "Ёжик#RU1");
        assert_eq!(a.note, "заметка");
        assert_eq!(a.tags, vec!["main", "смурф"]);
        assert!(!a.has_login && !a.has_password);
        assert_eq!(a.puuid, None);
        assert_eq!(a.cache, None);
        assert_eq!(a.secret_ref.len(), 36, "UUID");

        let all = db.list_accounts().unwrap();
        assert_eq!(all, vec![a]);
    }

    #[test]
    fn duplicates_are_rejected_case_insensitively() {
        let mut db = Db::open_in_memory().unwrap();
        db.insert_account(&input("Ёжик#RU1", Region::Ru)).unwrap();
        let err = db.insert_account(&input("ЁЖИК#ru1", Region::Ru)).unwrap_err();
        assert_eq!(err, AppError::DuplicateAccount);
        // Тот же Riot ID в другом регионе — можно.
        db.insert_account(&input("Ёжик#RU1", Region::Euw)).unwrap();
    }

    #[test]
    fn snapshot_is_cached_and_renames_account() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Old#EUW", Region::Euw)).unwrap();
        db.save_snapshot(a.id, &snapshot("puuid-1", "New Name#EUW"), 1000).unwrap();

        let a = db.get_account(a.id).unwrap();
        assert_eq!(a.puuid.as_deref(), Some("puuid-1"));
        assert_eq!(a.riot_id.to_string(), "New Name#EUW");
        let cache = a.cache.expect("кэш");
        assert_eq!(cache.summoner_level, 321);
        assert_eq!(cache.ranked.solo.unwrap().rank_label(), "Золото II");
        assert_eq!(cache.fetched_at, 1000);

        // Повторное сохранение обновляет кэш, а не добавляет строку.
        db.save_snapshot(a.id, &snapshot("puuid-1", "New Name#EUW"), 2000).unwrap();
        assert_eq!(db.get_account(a.id).unwrap().cache.unwrap().fetched_at, 2000);
    }

    #[test]
    fn same_puuid_on_two_accounts_is_a_duplicate() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("One#EUW", Region::Euw)).unwrap();
        let b = db.insert_account(&input("Two#EUW", Region::Euw)).unwrap();
        db.save_snapshot(a.id, &snapshot("same", "One#EUW"), 1).unwrap();
        let err = db.save_snapshot(b.id, &snapshot("same", "One#EUW"), 1).unwrap_err();
        assert_eq!(err, AppError::DuplicateAccount);
    }

    #[test]
    fn lcu_and_api_puuids_are_stored_separately() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#RU1", Region::Ru)).unwrap();
        db.save_snapshot(a.id, &snapshot("api-puuid", "Name#RU1"), 1).unwrap();
        let lcu = AccountSnapshot {
            source: DataSource::Lcu,
            ..snapshot("lcu-puuid", "Name#RU1")
        };
        db.save_snapshot(a.id, &lcu, 2).unwrap();

        let a = db.get_account(a.id).unwrap();
        assert_eq!(a.puuid.as_deref(), Some("api-puuid"), "PUUID API не затёрт");
        assert_eq!(a.lcu_puuid.as_deref(), Some("lcu-puuid"));
        assert_eq!(a.cache.unwrap().fetched_at, 2);

        // Тот же LCU PUUID у другого аккаунта — дубликат.
        let b = db.insert_account(&input("Other#RU1", Region::Ru)).unwrap();
        assert_eq!(db.save_snapshot(b.id, &lcu, 3).unwrap_err(), AppError::DuplicateAccount);

        // Смена региона сбрасывает оба PUUID.
        let a = db.update_account(a.id, &input("Name#RU1", Region::Euw), false).unwrap();
        assert!(a.puuid.is_none() && a.lcu_puuid.is_none());
    }

    #[test]
    fn changing_riot_id_drops_puuid_and_cache() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        db.save_snapshot(a.id, &snapshot("p", "Name#EUW"), 1).unwrap();

        // Только регистр — тот же аккаунт, кэш остаётся.
        let a = db.update_account(a.id, &input("NAME#euw", Region::Euw), false).unwrap();
        assert!(a.cache.is_some() && a.puuid.is_some());

        // Другой регион — кэш и PUUID сбрасываются.
        let a = db.update_account(a.id, &input("NAME#euw", Region::Eune), false).unwrap();
        assert!(a.cache.is_none() && a.puuid.is_none());
    }

    #[test]
    fn delete_cascades_to_cache() {
        let mut db = Db::open_in_memory().unwrap();
        let a = db.insert_account(&input("Name#EUW", Region::Euw)).unwrap();
        db.save_snapshot(a.id, &snapshot("p", "Name#EUW"), 1).unwrap();
        db.delete_account(a.id).unwrap();
        assert_eq!(db.get_account(a.id).unwrap_err(), AppError::AccountMissing);
        let left: i64 = db
            .conn
            .query_row("SELECT COUNT(*) FROM account_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
        assert_eq!(db.delete_account(a.id).unwrap_err(), AppError::AccountMissing);
    }

    #[test]
    fn settings_roundtrip() {
        let mut db = Db::open_in_memory().unwrap();
        assert_eq!(db.setting("ddragon_version").unwrap(), None);
        db.set_setting("ddragon_version", "16.21.1").unwrap();
        db.set_setting("ddragon_version", "16.22.1").unwrap();
        assert_eq!(db.setting("ddragon_version").unwrap().as_deref(), Some("16.22.1"));
        db.delete_setting("ddragon_version").unwrap();
        assert_eq!(db.setting("ddragon_version").unwrap(), None);
    }
}

#[cfg(test)]
mod bench {
    use super::*;
    use crate::riot::{PlayerLine, PlayerStats, TeamDetails};

    /// Замер: `cargo test --release archive_bench -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn archive_bench() {
        let mut db = Db::open_in_memory().unwrap();
        let input = AccountInput { riot_id: RiotId::parse("Me#EUW").unwrap(), region: Region::Euw, note: String::new(), tags: vec![], friend: false };
        let a = db.insert_account(&input).unwrap();
        let stats = |n: usize| PlayerStats {
            champion_id: n as i32,
            champion: format!("Чемпион {n}"),
            items: vec![1, 2, 3, 4, 5, 6, 7],
            ..Default::default()
        };
        for i in 0..3000 {
            let id = format!("EUW1_{i}");
            let line = |p: usize, me: bool| PlayerLine {
                riot_id: RiotId::parse(&format!("Player{}#EUW", (i * 7 + p) % 500)).ok(),
                is_me: me,
                stats: stats(p),
            };
            let team = |from: usize, me: bool| TeamDetails {
                win: true,
                towers: 1,
                dragons: 1,
                barons: 1,
                players: (from..from + 5).map(|p| line(p, me && p == from)).collect(),
            };
            let summary = MatchSummary {
                id: id.clone(),
                win: true,
                remake: false,
                queue_id: 420,
                played_at: i as i64,
                duration_secs: 1800,
                stats_version: crate::riot::models::MATCH_STATS_VERSION,
                me: stats(0),
            };
            let details = MatchDetails {
                id,
                queue_id: 420,
                played_at: i as i64,
                duration_secs: 1800,
                remake: false,
                version: crate::riot::models::MATCH_DETAILS_VERSION,
                teams: vec![team(0, true), team(5, false)],
            };
            db.archive_game(a.id, &summary, &details).unwrap();
        }
        for _ in 0..2 {
            let t = std::time::Instant::now();
            let games = db.archived_matches(a.id, None).unwrap();
            let t_games = t.elapsed();
            let t = std::time::Instant::now();
            let players = db.archived_players(a.id).unwrap();
            let t_players = t.elapsed();
            println!("игры: {} за {t_games:?}; игроки: {} игр за {t_players:?}", games.len(), players.len());
        }
    }
}
