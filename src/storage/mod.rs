//! Хранилище приложения: SQLite для обычных данных + системное хранилище для секретов.
//!
//! `Storage` — единая точка входа. Она следит, чтобы база и хранилище паролей
//! менялись согласованно (например, при удалении аккаунта удаляется и его пароль).

pub mod db;
pub mod secrets;

use std::fmt;
use std::path::{Path, PathBuf};

use zeroize::Zeroize;

pub use db::{Account, AccountId, AccountInput, ArchivedPlayer, CachedProfile, Db, normalize_tags, unix_now};
pub(crate) use db::same_riot_id;
pub use secrets::{Credentials, Secrets};

use crate::ban::Ban;
use crate::error::{AppError, AppResult};
use crate::penalty::Penalty;
use crate::riot::{AccountSnapshot, ApiKey, MatchDetails, MatchSummary, RiotId};

pub const APP_DIR: &str = "lol-account-manager";
pub const DB_FILE: &str = "accounts.db";
/// Переменная окружения с другой папкой данных (для тестов и экспериментов).
pub const DATA_DIR_ENV: &str = "LOLAM_DATA_DIR";

/// Папка данных приложения (создаётся при первом обращении):
/// - Windows: `%APPDATA%\lol-account-manager`
/// - Linux:   `~/.local/share/lol-account-manager`
///
/// Переменная окружения `LOLAM_DATA_DIR` задаёт другую папку (для тестов и экспериментов).
pub fn data_dir() -> AppResult<PathBuf> {
    let dir = match std::env::var_os(DATA_DIR_ENV) {
        Some(custom) => PathBuf::from(custom),
        None => dirs::data_dir()
            .ok_or_else(|| AppError::Io("не найдена папка данных пользователя".into()))?
            .join(APP_DIR),
    };
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Что сделать с логином или паролем при редактировании аккаунта.
pub enum SecretChange {
    /// Не трогать (поле в форме оставили пустым).
    Keep,
    /// Удалить.
    Clear,
    /// Заменить новым значением.
    Set(String),
}

impl SecretChange {
    /// Прежнее значение затирается в памяти, а не просто освобождается.
    fn apply(mut self, slot: &mut Option<String>) {
        match &mut self {
            Self::Keep => {}
            Self::Clear => slot.zeroize(),
            Self::Set(value) => {
                slot.zeroize();
                // take() — забрать строку: у SecretChange есть Drop, просто вынуть её нельзя.
                *slot = Some(std::mem::take(value));
            }
        }
    }
}

/// Новый логин или пароль затирается вместе с командой (см. `Secret` в messages.rs).
impl Drop for SecretChange {
    fn drop(&mut self) {
        if let Self::Set(value) = self {
            value.zeroize();
        }
    }
}

// Debug вручную: значение `Set(...)` — это пароль, печатать его нельзя.
impl fmt::Debug for SecretChange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Keep => "Keep",
            Self::Clear => "Clear",
            Self::Set(_) => "Set(***)",
        })
    }
}

pub struct Storage {
    db: Db,
    secrets: Secrets,
}

impl Storage {
    /// Обычный режим: база в папке данных приложения, секреты в системном хранилище.
    pub fn open_default() -> AppResult<Self> {
        Self::open(&data_dir()?.join(DB_FILE), Secrets::new())
    }

    pub fn open(db_path: &Path, secrets: Secrets) -> AppResult<Self> {
        Ok(Self {
            db: Db::open(db_path)?,
            secrets,
        })
    }

    pub fn default_db_path() -> AppResult<PathBuf> {
        Ok(data_dir()?.join(DB_FILE))
    }

    // ----- Чтение -----------------------------------------------------------

    pub fn list_accounts(&self) -> AppResult<Vec<Account>> {
        self.db.list_accounts()
    }

    pub fn get_account(&self, id: AccountId) -> AppResult<Account> {
        self.db.get_account(id)
    }

    /// Логин и пароль аккаунта — для кнопок «Скопировать» и формы редактирования.
    pub fn credentials(&self, id: AccountId) -> AppResult<Credentials> {
        let account = self.db.get_account(id)?;
        if !account.has_login && !account.has_password {
            return Ok(Credentials::default()); // в хранилище даже не ходим
        }
        self.secrets.credentials(&account.secret_ref)
    }

    // ----- Изменение --------------------------------------------------------

    /// Добавляет аккаунт. Если сохранить логин/пароль не удалось, аккаунт тоже
    /// не добавляется — чтобы не было «аккаунта с потерянным паролем».
    pub fn add_account(&mut self, input: &AccountInput, creds: Credentials) -> AppResult<Account> {
        let account = self.db.insert_account(input)?;
        if creds.is_empty() {
            return Ok(account);
        }
        if let Err(e) = self.secrets.set_credentials(&account.secret_ref, &creds) {
            // Откат: удаляем только что добавленную строку. Ошибку удаления
            // игнорируем (`let _ =`) — главное вернуть исходную ошибку хранилища.
            let _ = self.db.delete_account(account.id);
            return Err(e);
        }
        self.db
            .set_credential_flags(account.id, creds.login.is_some(), creds.password.is_some())?;
        self.db.get_account(account.id)
    }

    /// Редактирование: обычные поля + отдельные решения для логина и пароля.
    /// `same_player` — см. [`Db::update_account`].
    ///
    /// Сначала секреты: если хранилище паролей недоступно, не меняется ничего. Не
    /// сохранилась база — возвращаем прежние логин и пароль.
    pub fn update_account(
        &mut self,
        id: AccountId,
        input: &AccountInput,
        login: SecretChange,
        password: SecretChange,
        same_player: bool,
    ) -> AppResult<Account> {
        let secret_ref = self.db.get_account(id)?.secret_ref;
        let mut previous = None;
        let mut flags = None;
        if !matches!((&login, &password), (SecretChange::Keep, SecretChange::Keep)) {
            let mut creds = self.secrets.credentials(&secret_ref)?;
            previous = Some(creds.clone());
            login.apply(&mut creds.login);
            password.apply(&mut creds.password);
            // take() — забрать значение из поля (у Credentials есть Drop, просто
            // «вынуть» поле из него компилятор не даст).
            let creds = Credentials::new(creds.login.take(), creds.password.take());
            self.secrets.set_credentials(&secret_ref, &creds)?;
            flags = Some((creds.login.is_some(), creds.password.is_some()));
        }

        let mut saved = self.db.update_account(id, input, same_player).map(drop);
        if let (Ok(()), Some((has_login, has_password))) = (&saved, flags) {
            saved = self.db.set_credential_flags(id, has_login, has_password);
        }
        if let Err(e) = saved {
            if let Some(previous) = previous {
                // Ошибку отката игнорируем — главное вернуть исходную.
                let _ = self.secrets.set_credentials(&secret_ref, &previous);
            }
            return Err(e);
        }
        self.db.get_account(id)
    }

    /// Записать бан аккаунта (`None` — бана нет).
    pub fn set_ban(&mut self, id: AccountId, ban: Option<&Ban>) -> AppResult<()> {
        self.db.set_ban(id, ban)
    }

    pub fn penalties(&self, id: AccountId) -> AppResult<Vec<Penalty>> {
        self.db.penalties(id)
    }

    pub fn set_penalties(&mut self, id: AccountId, penalties: &[Penalty]) -> AppResult<()> {
        self.db.set_penalties(id, penalties)
    }

    /// Удаляет аккаунт вместе с логином и паролем.
    /// Сначала секреты: если хранилище недоступно, аккаунт останется на месте
    /// и пароль не «осиротеет» в системе без возможности его удалить из приложения.
    pub fn delete_account(&mut self, id: AccountId) -> AppResult<()> {
        let account = self.db.get_account(id)?;
        self.secrets.delete_credentials(&account.secret_ref)?;
        self.db.delete_account(id)
    }

    /// Сохраняет результат обновления из Riot API.
    pub fn save_snapshot(&mut self, id: AccountId, snapshot: &AccountSnapshot) -> AppResult<()> {
        self.db.save_snapshot(id, snapshot, unix_now())
    }

    pub fn add_history(&mut self, id: AccountId, points: &[crate::history::RankPoint]) -> AppResult<()> {
        self.db.add_history(id, points)
    }

    // ----- Архив игр (см. Db) -----------------------------------------------

    pub fn archived_matches(&self, id: AccountId, limit: Option<usize>) -> AppResult<Vec<MatchSummary>> {
        self.db.archived_matches(id, limit)
    }

    pub fn archived_details(&self, id: AccountId, match_id: &str) -> AppResult<Option<MatchDetails>> {
        self.db.archived_details(id, match_id)
    }

    pub fn save_details(&mut self, id: AccountId, details: &MatchDetails) -> AppResult<()> {
        self.db.save_details(id, details)
    }

    pub fn matches_without_details(&self, id: AccountId, limit: usize) -> AppResult<Vec<String>> {
        self.db.matches_without_details(id, limit)
    }

    pub fn matches_with_details(&self, id: AccountId) -> AppResult<std::collections::HashSet<String>> {
        self.db.matches_with_details(id)
    }

    pub fn archive_game(&mut self, id: AccountId, game: &MatchSummary, details: &MatchDetails) -> AppResult<()> {
        self.db.archive_game(id, game, details)
    }

    pub fn repair_games(
        &mut self,
        after: i64,
        limit: usize,
        names: &std::collections::HashMap<i32, String>,
    ) -> AppResult<(Option<i64>, usize)> {
        self.db.repair_games(after, limit, names)
    }

    pub fn repair_cached_games(&mut self) -> AppResult<()> {
        self.db.repair_cached_games()
    }

    pub fn archived_players(&self, id: AccountId) -> AppResult<std::collections::HashMap<String, Vec<ArchivedPlayer>>> {
        self.db.archived_players(id)
    }

    pub fn meetings(&self, players: &[RiotId], since: i64) -> AppResult<Vec<(RiotId, crate::lobby::Meeting)>> {
        self.db.meetings(players, since)
    }

    pub fn settings_with_prefix(&self, prefix: &str) -> AppResult<Vec<(String, String)>> {
        self.db.settings_with_prefix(prefix)
    }

    // ----- Настройки --------------------------------------------------------

    pub fn setting(&self, key: &str) -> AppResult<Option<String>> {
        self.db.setting(key)
    }

    pub fn set_setting(&mut self, key: &str, value: &str) -> AppResult<()> {
        self.db.set_setting(key, value)
    }

    pub fn delete_setting(&mut self, key: &str) -> AppResult<()> {
        self.db.delete_setting(key)
    }

    // ----- API-ключ ---------------------------------------------------------

    pub fn api_key(&self) -> AppResult<Option<ApiKey>> {
        self.secrets.api_key()
    }

    pub fn set_api_key(&self, raw: &str) -> AppResult<()> {
        self.secrets.set_api_key(raw)
    }

    pub fn delete_api_key(&self) -> AppResult<()> {
        self.secrets.delete_api_key()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riot::Region;

    /// Правка сохраняется целиком или никак. Работает с НАСТОЯЩИМ хранилищем паролей ОС
    /// (отдельное имя сервиса, за собой убирает). Запуск: `cargo test -- --ignored`.
    #[test]
    #[ignore = "использует системное хранилище паролей"]
    fn failed_edit_changes_neither_fields_nor_credentials() {
        let secrets = Secrets::with_service(&format!("lol-account-manager-test-{}", uuid::Uuid::new_v4()));
        let mut storage = Storage { db: Db::open_in_memory().unwrap(), secrets };
        let input = |id: &str, note: &str| AccountInput {
            riot_id: RiotId::parse(id).unwrap(),
            region: Region::Euw,
            note: note.into(),
            tags: vec![],
            friend: false,
        };
        let creds = Credentials::new(Some("login".into()), Some("old".into()));
        let id = storage.add_account(&input("One#EUW", "было"), creds.clone()).unwrap().id;
        storage.add_account(&input("Two#EUW", ""), Credentials::default()).unwrap();

        // База отказала (ник занят) — пароль вернулся прежний.
        let taken = storage.update_account(id, &input("Two#EUW", "стало"), SecretChange::Keep, SecretChange::Set("new".into()), false);
        let after_taken = (storage.credentials(id).unwrap(), storage.get_account(id).unwrap());
        // Хранилище отказало (пароль слишком длинный) — поля прежние.
        let long = storage.update_account(id, &input("Three#EUW", "стало"), SecretChange::Keep, SecretChange::Set("x".repeat(10_000)), false);
        let after_long = (storage.credentials(id).unwrap(), storage.get_account(id).unwrap());
        // Сначала убираем за собой, потом проверяем: упавший assert не оставит запись в системе.
        storage.delete_account(id).unwrap();

        assert_eq!(taken.unwrap_err(), AppError::DuplicateAccount);
        assert_eq!(long.unwrap_err(), AppError::SecretTooLong);
        for (left, account) in [after_taken, after_long] {
            assert_eq!(left, creds);
            assert_eq!((account.riot_id.to_string().as_str(), account.note.as_str()), ("One#EUW", "было"));
        }
    }
}
