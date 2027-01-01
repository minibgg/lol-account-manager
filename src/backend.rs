//! Фоновый поток: tokio-runtime, база, хранилище паролей, Riot API, буфер обмена.
//!
//! Зачем отдельный поток. eframe рисует окно в главном потоке и вызывает `App::ui`
//! десятки раз в секунду. Если там ждать сеть (сотни миллисекунд) или хранилище
//! паролей, окно «замёрзнет». Поэтому всё медленное живёт здесь, а окно только
//! отправляет [`Command`] и забирает [`Event`] — ни того, ни другого оно не ждёт.
//!
//! Внутри потока работает tokio-runtime. Он выполняет задачи (tasks) — async-функции,
//! запущенные через `tokio::spawn`. Пока задача ждёт ответа сети на `.await`, поток
//! свободен и выполняет другие задачи. Похоже на Promise в JS, только задачи могут
//! идти и по-настоящему параллельно, на нескольких потоках.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use crate::ban::{self, Ban, BanChange, LoginInfo};
use crate::clash::{self, ClashHistory, ClashPhase, ClashPlayer, ClashState, ClashTeam, HistoryRequest};
use crate::clipboard::{self, Clearing, SecretClipboard};
use crate::draft::{Draft, DraftSettings, DraftState, Request, SETTLE, Tick};
use crate::error::{AppError, AppResult};
use crate::guest::{GUEST_ID, Guests};
use crate::hello;
use crate::history::Queue;
use crate::images::{self, ImageCache};
use crate::launcher;
use crate::lcu::models::{ChatParticipant, LcuDraft};
use crate::lcu::riot_client;
use crate::lcu::{LcuClient, LcuStatus, lockfile};
use crate::lobby::{self, LiveGame, LobbyPhase, LobbyPlayer, LobbyState, PlayerProfile};
use crate::lobby_cache::{Job, LobbyCache, PlayerStore};
use crate::penalty;
use crate::messages::{Command, CredentialKind, Event, HistoryProgress, ImportReport, LeagueDirInfo, Secret};
use crate::riot::{
    AccountSnapshot, ApiKey, DataSource, Inventory, MatchDetails, MatchSummary, PlayerStats, RankedQueues, Region, RiotClient,
    RiotId,
};
use crate::riot::client::HISTORY_PAGE;
use crate::riot::models::{CurrentGameDto, has_assigned_roles};
use crate::storage::{
    Account, AccountId, AccountInput, Credentials, SecretChange, Storage, same_riot_id, unix_now,
};
use crate::transfer;
use crate::update::{self, UpdateInfo, Updater, Version};
use crate::vault;

/// Сколько аккаунтов обновляются одновременно. Остальные ждут в очереди:
/// так карточки обновляются по одной сверху вниз, а не все разом в самом конце.
const PARALLEL_REFRESHES: usize = 3;

/// На каком сервере проверять ключ. Ключ общий для всех регионов, подойдёт любой.
const KEY_CHECK_REGION: Region = Region::Euw;

/// Как часто проверять, запущен ли клиент League и в какой аккаунт выполнен вход.
/// Проверка дешёвая: чтение маленького файла и пара запросов к 127.0.0.1.
const LCU_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Как часто перечитывать бан, когда клиент уже ответил, кто в него вошёл.
const BAN_RECHECK_INTERVAL: Duration = Duration::from_secs(60);

/// Как часто смотреть, что с лобби (выбор чемпионов идёт быстро — чаще, чем LCU_POLL_INTERVAL).
const LOBBY_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Как часто смотреть на сам выбор чемпионов, пока включён автобан или клавиши заклинаний.
const DRAFT_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Как часто смотреть турнир Clash. Сетка меняется раз в раунд — чаще не нужно.
const CLASH_POLL_INTERVAL: Duration = Duration::from_secs(15);
/// Как часто перечитывать расписание турниров Clash (оно меняется редко).
const CLASH_SCHEDULE_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// Как часто спрашиваем Riot API, не в игре ли остальные аккаунты (по запросу на аккаунт).
const LIVE_POLL_INTERVAL: Duration = Duration::from_secs(150);
/// Первый такой опрос — вскоре после запуска.
const LIVE_FIRST_POLL: Duration = Duration::from_secs(20);

/// Сколько последних игр архива сверять с ответом Riot API (чтобы не загружать их снова).
const KNOWN_MATCHES: usize = 100;

/// Сколько подробностей игр догружать в архив из клиента League за одно обновление.
const DETAILS_PER_REFRESH: usize = 20;

/// После такого перерыва игр могло набраться больше двадцати, которые отдаёт обычный запрос.
const LONG_BREAK: i64 = 6 * 3600;

/// Через сколько после конца игры пробуем обновить аккаунт (каждая следующая попытка —
/// только если предыдущая ничего нового не принесла). Последняя — на случай, если список игр
/// спрашивали незадолго до конца игры: клиент помнит его минут пять.
const AFTER_GAME_RETRIES: [Duration; 4] = [
    Duration::from_secs(3),
    Duration::from_secs(12),
    Duration::from_secs(40),
    Duration::from_secs(300),
];
/// Сколько после конца игры ждём с обновлением остальных игроков лобби: к этому времени клиент
/// знает новые LP, даже если саму игру ещё не записал.
const LOBBY_EXPIRE_WAIT: Duration = Duration::from_secs(75);

/// Аккаунт не из списка только что вошёл в клиент: когда спрашивать его ранг. Клиент сразу
/// после входа может ещё не отвечать, а без ранга до первой игры сессию не посчитать.
const GUEST_RETRIES: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(40),
];

/// Сколько лобби ждёт русские названия чемпионов, прежде чем взять их у клиента League.
const CHAMPION_NAMES_WAIT: Duration = Duration::from_secs(3);

/// Отметка (в настройках), что игры, сохранённые прежними версиями, уже поправлены
/// (см. `Worker::repair_archive`).
const ARCHIVE_REPAIRED_SETTING: &str = "archive_repaired";
/// Сколько игр архива править за один раз и сколько отдыхать между разами: база в это время
/// занята, а она нужна и остальным.
const REPAIR_BATCH: usize = 200;
const REPAIR_PAUSE: Duration = Duration::from_millis(20);

/// Настройка (в SQLite) с папкой игры, если она не находится сама.
pub const LEAGUE_DIR_SETTING: &str = "league_dir";

/// Настройка «проверять обновления при запуске»: «0» — выключено, иначе включено.
pub const UPDATE_CHECK_SETTING: &str = "update_check";
/// Версия, чей раздел «Что нового» пользователь уже закрыл (✕ на строке над списком).
pub const WHATS_NEW_SETTING: &str = "whats_new_seen";
/// Ключ настройки «принимать найденную игру автоматически» («1» — да).
pub const AUTO_ACCEPT_SETTING: &str = "auto_accept";
/// Ключ настроек автобана и клавиш заклинаний (JSON, см. [`DraftSettings`]).
pub const DRAFT_SETTING: &str = "draft";

/// Ключ настройки «спрашивать Windows Hello перед копированием пароля» («1» — да).
pub const HELLO_LOCK_SETTING: &str = "hello_lock";
/// После успешной проверки Windows Hello столько времени не спрашиваем снова:
/// «Войти» и следом «Пароль» — одно действие, а не два.
const HELLO_GRACE: Duration = Duration::from_secs(120);

/// Первая проверка обновлений — чуть погодя после запуска, чтобы не мешать загрузке списка.
const UPDATE_FIRST_CHECK: Duration = Duration::from_secs(8);
/// Приложение может работать сутками — проверяем ещё и раз в 30 минут.
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(30 * 60);
/// Как часто сообщать окну о ходе скачивания.
const UPDATE_PROGRESS_STEP: Duration = Duration::from_millis(100);

/// Буфер обмена занят другой программой: сколько раз и как часто пробуем его очистить.
const CLIPBOARD_CLEAR_ATTEMPTS: u32 = 30;
const CLIPBOARD_RETRY: Duration = Duration::from_secs(1);

/// Сколько ошибок клиента подряд терпим, прежде чем считать, что лобби закончилось.
const LOBBY_MAX_FAILURES: u32 = 5;
/// Скольких игроков лобби загружаем из клиента одновременно. По одному было бы долго, а
/// всех десятерых разом — лишняя нагрузка, пока грузится сама игра.
const PARALLEL_LOBBY_REQUESTS: usize = 5;
/// Сколько ждём Riot API ради рангов одного игрока Clash.
const CLASH_RANKS_WAIT: Duration = Duration::from_secs(5);

/// Сколько окно ждёт фоновый поток при выходе.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(3);

/// Как открыть хранилище. `Box<dyn FnOnce...>` — «какая-то функция, которую можно
/// вызвать один раз». В приложении это папка данных и системное хранилище паролей,
/// в тестах — временная папка и отдельное имя сервиса.
pub type OpenStorage = Box<dyn FnOnce() -> AppResult<Storage> + Send>;

pub struct BackendConfig {
    pub open_storage: OpenStorage,
    pub clipboard_clear_after: Duration,
    /// Куда складывать скачанные иконки и эмблемы.
    pub image_cache_dir: PathBuf,
    /// Куда скачивать установщик новой версии.
    pub update_dir: PathBuf,
    /// Самим проверять обновления (при запуске и раз в 30 минут). В тестах выключено:
    /// им незачем ходить в сеть.
    pub auto_update_check: bool,
    /// Искать клиент League. В тестах выключено: иначе открытый на этом компьютере
    /// клиент отвечал бы им, и результат зависел бы от того, запущен ли он.
    pub find_league: bool,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            open_storage: Box::new(Storage::open_default),
            clipboard_clear_after: clipboard::CLEAR_AFTER,
            image_cache_dir: images::default_cache_dir(),
            update_dir: update::default_dir(),
            auto_update_check: true,
            find_league: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Ручка для окна
// ---------------------------------------------------------------------------

/// То, что держит окно: конец канала команд, конец канала событий и сам поток.
pub struct Backend {
    /// `Option` — чтобы при выходе сначала закрыть канал, а потом ждать поток.
    commands: Option<UnboundedSender<Command>>,
    events: UnboundedReceiver<Event>,
    thread: Option<JoinHandle<()>>,
}

impl Backend {
    /// Запуск с настоящими базой и хранилищем паролей.
    pub fn start(ctx: egui::Context) -> Self {
        Self::start_with(ctx, BackendConfig::default())
    }

    pub fn start_with(ctx: egui::Context, config: BackendConfig) -> Self {
        // Два канала: команды (окно → фон) и события (фон → окно).
        // unbounded — очередь без ограничения длины, поэтому `send` никогда не ждёт.
        // Именно это нужно окну: оно не должно блокироваться ни на чём.
        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let events = EventSink { tx: event_tx, ctx };

        // `move` переносит command_rx, events и config во владение нового потока.
        // Поток не запустится, только если у системы кончились ресурсы — тогда
        // работать всё равно невозможно, поэтому expect (паника с понятным текстом).
        let thread = std::thread::Builder::new()
            .name("backend".into())
            .spawn(move || run_thread(command_rx, events, config))
            .expect("не удалось запустить фоновый поток");

        Self {
            commands: Some(command_tx),
            events: event_rx,
            thread: Some(thread),
        }
    }

    /// Отправить команду. Возвращается сразу.
    pub fn send(&self, command: Command) {
        let Some(tx) = &self.commands else { return };
        // Ошибка — только если фоновый поток уже завершился (например, не открылась база).
        if tx.send(command).is_err() {
            warn!("фоновый поток остановлен, команда не выполнена");
        }
    }

    /// Следующее событие, если оно уже пришло. `try_recv` не ждёт:
    /// при пустой очереди сразу возвращает ошибку, а мы превращаем её в `None`.
    pub fn try_recv(&mut self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

/// `Drop` — код, который Rust вызывает сам, когда значение уничтожается.
/// `Backend` живёт внутри `App`, поэтому это происходит при закрытии окна.
impl Drop for Backend {
    fn drop(&mut self) {
        // 1. Закрываем канал команд: цикл в фоне получит `None` и завершится.
        drop(self.commands.take());
        // 2. Ждём поток (при выходе он стирает пароль из буфера обмена, если тот
        //    ещё там), но недолго: зависший запрос не должен держать окно.
        let Some(thread) = self.thread.take() else { return };
        let deadline = Instant::now() + SHUTDOWN_WAIT;
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if thread.is_finished() {
            let _ = thread.join();
        } else {
            warn!("фоновый поток не завершился за {} с", SHUTDOWN_WAIT.as_secs());
        }
    }
}

// ---------------------------------------------------------------------------
// Фоновый поток
// ---------------------------------------------------------------------------

/// Отправка событий в окно.
///
/// egui перерисовывает окно, только когда что-то происходит (мышь, клавиатура).
/// Событие из другого потока само его не разбудит, поэтому после отправки зовём
/// `request_repaint()` — окно перерисуется и заберёт событие.
#[derive(Clone)]
struct EventSink {
    tx: UnboundedSender<Event>,
    ctx: egui::Context,
}

impl EventSink {
    fn send(&self, event: Event) {
        // Ошибка — окно уже закрыто, показывать событие некому.
        if self.tx.send(event).is_ok() {
            self.ctx.request_repaint();
        }
    }
}

fn run_thread(commands: UnboundedReceiver<Command>, events: EventSink, config: BackendConfig) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("backend-worker")
        .enable_all() // таймеры и сеть
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(e) => {
            events.send(Event::StartupFailed(AppError::Internal(format!("tokio: {e}"))));
            return;
        }
    };

    let clipboard = SecretClipboard::new();
    // block_on — выполнить async-функцию до конца, блокируя ЭТОТ поток (не окно).
    runtime.block_on(run(commands, events, config, clipboard.clone()));

    // Окно закрылось. Незаконченные задачи прерываются, а операциям с базой
    // и хранилищем паролей, которые уже выполняются, даём до 2 секунд.
    runtime.shutdown_timeout(Duration::from_secs(2));
    // Таймеры очистки буфера прерваны вместе с задачами — чистим сами.
    // Буфер бывает на миг занят другой программой — тогда пробуем ещё несколько раз.
    for _ in 0..5 {
        match clipboard.clear_if_ours(None) {
            Clearing::Cleared => info!("буфер обмена очищен при выходе"),
            Clearing::NotOurs => {}
            Clearing::Busy => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        }
        break;
    }
    info!("фоновый поток остановлен");
}

async fn run(
    mut commands: UnboundedReceiver<Command>,
    events: EventSink,
    config: BackendConfig,
    clipboard: SecretClipboard,
) {
    let worker = match Worker::start(events.clone(), config, clipboard).await {
        Ok(worker) => worker,
        Err(e) => {
            error!(error = %e, "фоновый поток не запустился");
            events.send(Event::StartupFailed(e));
            return;
        }
    };

    // recv() ждёт следующую команду (не занимая поток). None — канал закрыт:
    // окно закрылось и уничтожило свой конец канала.
    while let Some(command) = commands.recv().await {
        // Секреты в Debug замаскированы (см. messages.rs), поэтому логировать безопасно.
        debug!(?command, "команда");
        worker.handle(command);
    }
}

/// Выполнить блокирующую функцию (SQLite, хранилище паролей, буфер обмена)
/// в отдельном пуле потоков tokio и дождаться результата, не блокируя остальные задачи.
async fn blocking<T, F>(f: F) -> AppResult<T>
where
    F: FnOnce() -> AppResult<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| AppError::Internal("фоновая задача аварийно завершилась".into()))?
}

/// Что окно говорит слежению за выбором чемпионов (см. `Worker::watch_draft`).
#[derive(Default)]
struct DraftControl {
    settings: Mutex<DraftSettings>,
    /// В этой игре автобан отменили.
    skipped: AtomicBool,
    /// Что-то из этого изменилось: посмотреть сразу, не дожидаясь опроса.
    changed: Notify,
}

impl DraftControl {
    fn new(settings: DraftSettings) -> Self {
        Self { settings: Mutex::new(settings), ..Self::default() }
    }

    fn settings(&self) -> DraftSettings {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn set(&self, settings: DraftSettings) {
        let enabled = settings.ban.enabled;
        let before = std::mem::replace(&mut *self.settings.lock().unwrap_or_else(PoisonError::into_inner), settings);
        // Включили снова — значит, прошлое «отменить» уже не в счёт.
        if enabled && !before.ban.enabled {
            self.skipped.store(false, Ordering::SeqCst);
        }
        self.changed.notify_one();
    }

    fn skip(&self, skipped: bool) {
        self.skipped.store(skipped, Ordering::SeqCst);
        self.changed.notify_one();
    }
}

/// Всё, что нужно задачам. `Clone` дешёвый: внутри только `Arc` и клиенты,
/// которые сами по себе — указатели на общие данные.
#[derive(Clone)]
struct Worker {
    /// `Mutex`: соединение SQLite нельзя использовать из двух потоков одновременно.
    storage: Arc<Mutex<Storage>>,
    /// Основной источник данных: запущенный клиент League (без ключа и лимитов).
    lcu: LcuClient,
    /// Запасной источник: Riot API (нужен ключ). Для других серверов и закрытого клиента.
    riot: RiotClient,
    /// Иконки профиля и эмблемы рангов.
    images: ImageCache,
    events: EventSink,
    clipboard: SecretClipboard,
    clipboard_clear_after: Duration,
    /// Аккаунты, у которых сейчас загружается вся история игр. Убрать аккаунт отсюда —
    /// остановить загрузку: она проверяет это перед каждой игрой.
    loading_history: Arc<Mutex<HashSet<AccountId>>>,
    /// Аккаунты, которые сейчас обновляются или ждут очереди.
    refreshing: Arc<Mutex<HashSet<AccountId>>>,
    /// Аккаунты из клиента, которых нет в списке.
    guests: Arc<Mutex<Guests>>,
    /// Семафор — «N пропусков»: задача берёт пропуск перед обновлением и
    /// возвращает после. Когда пропуска кончились, следующие ждут.
    refresh_slots: Arc<Semaphore>,
    /// Позиции в недавних играх аккаунта из клиента (номер игры → «middle»): клиент
    /// знает их во время игры, а в истории игр потом часто отдаёт пустыми.
    positions: Arc<Mutex<HashMap<i64, String>>>,
    /// Данные игроков лобби: их приносят фоновые задачи, показывает `watch_lobby`.
    lobby: PlayerStore,
    /// Пропуска для этих задач: не больше [`PARALLEL_LOBBY_REQUESTS`] запросов сразу.
    lobby_slots: Arc<Semaphore>,
    /// Включена ли проверка Windows Hello перед копированием пароля.
    hello_lock: Arc<AtomicBool>,
    /// Принимать ли найденную игру автоматически (см. `watch_ready_check`).
    auto_accept: Arc<AtomicBool>,
    /// Проверять ли обновления самим (см. `watch_updates`).
    update_check: Arc<AtomicBool>,
    /// Автобан и клавиши заклинаний (см. `watch_draft`).
    draft: Arc<DraftControl>,
    /// До какого момента действует последняя успешная проверка Windows Hello.
    hello_ok_until: Arc<Mutex<Option<Instant>>>,
    /// Проверка и скачивание новой версии приложения.
    updater: Updater,
    /// Установщик уже скачивается. `AtomicBool` — флажок, который можно менять из
    /// разных потоков без Mutex.
    update_running: Arc<AtomicBool>,
}

impl Worker {
    async fn start(
        events: EventSink,
        config: BackendConfig,
        clipboard: SecretClipboard,
    ) -> AppResult<Self> {
        // Деструктуризация: разбираем структуру на поля-переменные.
        let BackendConfig {
            open_storage,
            clipboard_clear_after,
            image_cache_dir,
            update_dir,
            auto_update_check,
            find_league,
        } = config;
        // Открыть базу и найти папку клиента League (папка из настроек + стандартные
        // места) — всё это блокирующие операции с диском, поэтому в `blocking`.
        let (storage, (league_dir, dirs), update_check, hello_lock, auto_accept, draft, whats_new) = blocking(move || {
            let mut storage = open_storage()?;
            let whats_new = whats_new_pending(&mut storage)?;
            let custom = storage.setting(LEAGUE_DIR_SETTING)?;
            let update_check = update_check_enabled(storage.setting(UPDATE_CHECK_SETTING)?);
            let hello_lock = storage.setting(HELLO_LOCK_SETTING)?.as_deref() == Some("1");
            let auto_accept = storage.setting(AUTO_ACCEPT_SETTING)?.as_deref() == Some("1");
            let draft = DraftSettings::from_json(storage.setting(DRAFT_SETTING)?.as_deref());
            let league = if find_league {
                league_dirs(custom)
            } else {
                (LeagueDirInfo { custom, found: None }, Vec::new())
            };
            Ok((storage, league, update_check, hello_lock, auto_accept, draft, whats_new))
        })
        .await?;
        debug!(?dirs, "где искать клиент League");
        let lcu = LcuClient::new(dirs)?;

        let sink = events.clone();
        let riot = RiotClient::new()?.on_rate_limit_wait(move |wait| {
            sink.send(Event::RateLimitWait {
                secs: wait.as_secs().max(1),
            });
        });
        let images = ImageCache::new(image_cache_dir, riot.clone())?;

        let worker = Self {
            storage: Arc::new(Mutex::new(storage)),
            lcu,
            riot,
            images,
            events,
            clipboard,
            clipboard_clear_after,
            refreshing: Arc::default(),
            guests: Arc::default(),
            loading_history: Arc::default(),
            refresh_slots: Arc::new(Semaphore::new(PARALLEL_REFRESHES)),
            positions: Arc::default(),
            lobby: PlayerStore::default(),
            lobby_slots: Arc::new(Semaphore::new(PARALLEL_LOBBY_REQUESTS)),
            hello_lock: Arc::new(AtomicBool::new(hello_lock)),
            auto_accept: Arc::new(AtomicBool::new(auto_accept)),
            update_check: Arc::new(AtomicBool::new(update_check)),
            draft: Arc::new(DraftControl::new(draft.clone())),
            hello_ok_until: Arc::default(),
            updater: Updater::new(update_dir)?,
            update_running: Arc::default(),
        };

        // Хранилище паролей может быть недоступно (например, на Linux не запущен
        // Secret Service). Список из базы всё равно покажем, а ошибку — предупреждением.
        let has_api_key = match worker.with_storage(|s| s.api_key()).await {
            Ok(key) => {
                let has_key = key.is_some();
                worker.riot.set_api_key(key);
                has_key
            }
            Err(e) => {
                warn!(error = %e, "не удалось прочитать API-ключ");
                worker.events.send(Event::Warning(e));
                false
            }
        };
        info!(has_api_key, "фоновый поток запущен");
        worker.events.send(Event::Ready {
            has_api_key,
            league_dir,
            update_check,
            hello_lock,
            auto_accept,
            draft,
            whats_new,
        });
        worker.reload_accounts().await;

        // Отдельные задачи следят за клиентом League и за лобби всё время работы программы.
        tokio::spawn(worker.clone().watch_lcu());
        tokio::spawn(worker.clone().watch_ban());
        tokio::spawn(worker.clone().watch_lobby());
        tokio::spawn(worker.clone().watch_ready_check());
        tokio::spawn(worker.clone().watch_draft());
        tokio::spawn(worker.clone().watch_live_games());
        tokio::spawn(worker.clone().watch_clash());
        tokio::spawn(worker.clone().repair_archive());
        if auto_update_check {
            tokio::spawn(worker.clone().watch_updates());
        }
        Ok(worker)
    }

    // ----- Обновление приложения --------------------------------------------

    /// Проверяет обновления вскоре после запуска и потом раз в 30 минут —
    /// если это не выключено в настройках.
    async fn watch_updates(self) {
        // Установщик от прошлого обновления больше не нужен.
        self.updater.clean().await;
        tokio::time::sleep(UPDATE_FIRST_CHECK).await;
        loop {
            if self.update_check.load(Ordering::SeqCst) {
                self.check_update(false).await;
            }
            tokio::time::sleep(UPDATE_CHECK_INTERVAL).await;
        }
    }

    /// `manual` — проверку попросил пользователь. Фоновая проверка об ошибках молчит:
    /// нет интернета — значит, проверим в следующий раз.
    async fn check_update(&self, manual: bool) {
        match self.updater.check(Version::current()).await {
            Err(error) if !manual => debug!(%error, "не удалось проверить обновления"),
            result => self.events.send(Event::UpdateChecked { result, manual }),
        }
    }

    async fn install_update(&self, info: UpdateInfo) {
        // swap записывает true и возвращает прежнее значение: если там уже было true,
        // установщик уже скачивается (кнопку нажали дважды).
        if self.update_running.swap(true, Ordering::SeqCst) {
            return;
        }
        let result = self.download_and_launch(&info).await;
        self.update_running.store(false, Ordering::SeqCst);
        match result {
            Ok(()) => {
                info!(version = %info.version, "установщик запущен — закрываюсь");
                self.events.send(Event::UpdateInstalling);
            }
            Err(error) => {
                warn!(%error, "обновление не установлено");
                self.events.send(Event::UpdateFailed(error));
            }
        }
    }

    async fn download_and_launch(&self, info: &UpdateInfo) -> AppResult<()> {
        let installer = info
            .installer
            .as_ref()
            .ok_or_else(|| AppError::UpdateRejected("в выпуске нет установщика".into()))?;
        if !update::can_self_install() {
            return Err(AppError::UpdateRejected(
                "эта копия программы запущена не из папки установки".into(),
            ));
        }
        let events = self.events.clone();
        let mut last_report: Option<Instant> = None;
        let path = self
            .updater
            .download(installer, move |received, total| {
                // Куски приходят сотнями в секунду — окну хватит десяти сообщений.
                let due = last_report.is_none_or(|at| at.elapsed() >= UPDATE_PROGRESS_STEP);
                if due || received == total {
                    last_report = Some(Instant::now());
                    events.send(Event::UpdateProgress { received, total });
                }
            })
            .await?;
        blocking(move || update::launch_installer(&path)).await
    }

    /// Строку «обновлено до …» закрыли — больше не показывать её для этой версии.
    async fn dismiss_whats_new(&self) {
        let current = Version::current().to_string();
        let saved = self.with_storage(move |s| s.set_setting(WHATS_NEW_SETTING, &current)).await;
        if let Err(error) = saved {
            self.events.send(Event::Warning(error));
        }
    }

    /// Записать в базу галочку настроек. Действует она уже сейчас: её принял [`Self::handle`].
    /// Пишем нынешнее значение, а не то, с которым пришла команда: пока до неё дошла очередь,
    /// его могли поменять ещё раз.
    async fn save_flag(&self, key: &'static str, flag: &Arc<AtomicBool>) {
        let flag = Arc::clone(flag);
        let saved = self
            .with_storage(move |s| s.set_setting(key, if flag.load(Ordering::SeqCst) { "1" } else { "0" }))
            .await;
        if let Err(error) = saved {
            self.events.send(Event::Warning(error));
        }
    }

    /// То же для автобана и клавиш заклинаний.
    async fn save_draft(&self) {
        let control = Arc::clone(&self.draft);
        let saved = self.with_storage(move |s| s.set_setting(DRAFT_SETTING, &control.settings().to_json())).await;
        if let Err(error) = saved {
            self.events.send(Event::Warning(error));
        }
    }

    // ----- Инвентарь --------------------------------------------------------

    /// Инвентарь аккаунта. Клиент League отдаёт его только для аккаунта, в который
    /// выполнен вход: тогда берём свежий и запоминаем в базе (в настройках, по ключу
    /// `inventory_<id>` — числа и названия чемпионов и образов, ничего секретного). Для остальных аккаунтов
    /// — то, что запомнили в прошлый раз.
    async fn inventory(&self, id: AccountId) -> Option<Inventory> {
        let key = format!("inventory_{id}");
        let account = self.with_storage(move |s| s.get_account(id)).await.ok()?;
        let in_client = match self.lcu.status().await {
            LcuStatus::Connected { region, riot_id, puuid } => is_same_account(&account, region, &riot_id, &puuid),
            _ => false,
        };
        if in_client {
            match self.lcu.inventory(unix_now()).await {
                Ok(inventory) => {
                    if let Ok(json) = serde_json::to_string(&inventory) {
                        let key = key.clone();
                        let _ = self.with_storage(move |s| s.set_setting(&key, &json)).await;
                    }
                    return Some(inventory);
                }
                Err(error) => debug!(%error, "инвентарь из клиента не загрузился"),
            }
        }
        let saved = self.with_storage(move |s| s.setting(&key)).await.ok()??;
        serde_json::from_str(&saved).ok()
    }

    // ----- Windows Hello ----------------------------------------------------

    /// Показывает окно Windows Hello и ждёт ответа (в блокирующем потоке).
    async fn ask_hello(&self, reason: &'static str) -> AppResult<()> {
        blocking(move || hello::verify(reason)).await?;
        let mut until = self.hello_ok_until.lock().unwrap_or_else(PoisonError::into_inner);
        *until = Some(Instant::now() + HELLO_GRACE);
        Ok(())
    }

    /// Перед действием с паролями: если защита включена и недавней проверки нет —
    /// спрашиваем Windows Hello. Ошибка — человек не подтвердил, действие отменяется.
    async fn confirm_user(&self, reason: &'static str) -> AppResult<()> {
        if !self.hello_lock.load(Ordering::SeqCst) {
            return Ok(());
        }
        let recently = self
            .hello_ok_until
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|until| Instant::now() < until);
        if recently {
            return Ok(());
        }
        self.ask_hello(reason).await
    }

    /// Включает или выключает защиту. В обоих случаях сначала проверка Windows Hello:
    /// включение доказывает, что она на этом компьютере работает (иначе пароли стало бы
    /// не скопировать), а выключить защиту без проверки не должен мочь посторонний.
    async fn set_hello_lock(&self, enabled: bool) -> AppResult<bool> {
        self.ask_hello(if enabled {
            "LoL Account Manager: включить проверку перед копированием пароля"
        } else {
            "LoL Account Manager: выключить проверку перед копированием пароля"
        })
        .await?;
        self.with_storage(move |s| s.set_setting(HELLO_LOCK_SETTING, if enabled { "1" } else { "0" }))
            .await?;
        self.hello_lock.store(enabled, Ordering::SeqCst);
        info!(enabled, "проверка Windows Hello перед копированием пароля");
        Ok(enabled)
    }

    /// Следит за лобби и сообщает окну, если что-то изменилось. Кто в лобби — спрашивает у
    /// клиента раз в 2 секунды, а данные игроков показывает сразу, как только они пришли.
    async fn watch_lobby(self) {
        let mut cache = LobbyCache::new(self.lobby.clone());
        let mut last: Option<LobbyState> = None;
        let mut ticker = tokio::time::interval(LOBBY_POLL_INTERVAL);
        // Если опрос затянулся, не «догоняем» пропущенные тики пачкой.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // select! ждёт, что случится раньше: пора спросить клиент или пришёл чей-то ответ.
            tokio::select! {
                _ = ticker.tick() => self.poll_lobby(&mut cache).await,
                () = self.lobby.changed() => {}
            }
            // mem::take — забрать значение и оставить на его месте false.
            if std::mem::take(&mut cache.game_ended) {
                info!("игра закончилась — обновляю аккаунт из клиента");
                let worker = self.clone();
                tokio::spawn(async move {
                    // pin! закрепляет задачу на месте: её можно подождать, отвлечься и ждать дальше.
                    let mut refresh = std::pin::pin!(worker.refresh_after_game());
                    let done = tokio::time::timeout(LOBBY_EXPIRE_WAIT, &mut refresh).await.is_ok();
                    // Теперь клиент знает новые LP — пора обновить и тех, кто остался в лобби.
                    worker.lobby.expire();
                    if !done {
                        refresh.await;
                    }
                });
            }
            for job in cache.jobs(self.riot.has_api_key(), Instant::now()) {
                tokio::spawn(self.clone().run_lobby_job(job));
            }
            let state = cache.state();
            if last.as_ref() != Some(&state) {
                debug!(phase = ?state.phase, players = state.players.len(), "лобби");
                self.events.send(Event::Lobby(state.clone()));
                last = Some(state);
            }
        }
    }

    /// Автопринятие игры. Отдельно от `watch_lobby`: на «Принять» дают секунд десять, и
    /// опрос лобби не должен это задерживать.
    async fn watch_ready_check(self) {
        let mut ticker = tokio::time::interval(LOBBY_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if !self.auto_accept.load(Ordering::SeqCst) {
                continue;
            }
            match self.lcu.accept_ready_check().await {
                Ok(true) => info!("игра найдена — принял автоматически"),
                Ok(false) | Err(AppError::LcuNotRunning) => {}
                Err(error) => debug!(%error, "не удалось проверить или принять игру"),
            }
        }
    }

    /// Автобан и клавиши заклинаний (см. draft.rs). Отдельно от `watch_lobby`: там ждут данных
    /// десяти игроков, а здесь важна каждая секунда. Пока выключено и то и другое, клиент не
    /// спрашиваем вовсе.
    async fn watch_draft(self) {
        let mut draft = Draft::default();
        let mut shown = DraftState::default();
        loop {
            if !self.draft.settings().is_on() {
                draft = Draft::default();
                self.show_draft(&mut shown, DraftState::default());
                self.draft.changed.notified().await;
                continue;
            }
            let wait = match self.lcu.draft().await {
                Ok(Some(session)) => self.play_draft(&mut draft, &mut shown, &session).await,
                // Выбора чемпионов нет. Следующий начнём с чистого листа: и «отменить» на него
                // уже не действует.
                Ok(None) | Err(AppError::LcuNotRunning) => {
                    draft = Draft::default();
                    self.draft.skipped.store(false, Ordering::SeqCst);
                    self.show_draft(&mut shown, DraftState::default());
                    LOBBY_POLL_INTERVAL
                }
                // Один неудачный ответ — не повод всё забыть.
                Err(error) => {
                    debug!(%error, "не удалось посмотреть выбор чемпионов");
                    DRAFT_POLL_INTERVAL
                }
            };
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = self.draft.changed.notified() => {}
            }
        }
    }

    /// Идёт выбор чемпионов: показать, что происходит, и попросить клиент о том, что решил
    /// [`Draft`]. Возвращает, через сколько посмотреть снова.
    async fn play_draft(&self, draft: &mut Draft, shown: &mut DraftState, session: &LcuDraft) -> Duration {
        let tick = Tick {
            skipped: self.draft.skipped.load(Ordering::SeqCst),
            now: Instant::now(),
            unix_ms: unix_ms(),
        };
        let step = draft.step(&self.draft.settings(), session, tick);
        self.show_draft(shown, step.state);
        let mut wake = Instant::now() + DRAFT_POLL_INTERVAL;
        if let Some(at) = step.wake {
            wake = wake.min(at);
        }
        for request in step.requests {
            let result = match request {
                Request::Ban { action_id, champion_id, confirm } => {
                    self.lcu.ban_champion(action_id, champion_id, confirm).await
                }
                Request::Spells { d, f } => self.lcu.set_spells(d, f).await,
            };
            info!(?request, ?result, "выбор чемпионов: просим клиент");
            draft.answered(request, matches!(result, Ok(true)), Instant::now());
            wake = Instant::now() + SETTLE;
        }
        wake.saturating_duration_since(Instant::now())
    }

    /// Сообщить окну, что с автобаном и заклинаниями, — если это изменилось.
    fn show_draft(&self, shown: &mut DraftState, state: DraftState) {
        if *shown != state {
            self.events.send(Event::Draft(state.clone()));
            *shown = state;
        }
    }

    /// Раз в несколько минут спрашивает Riot API, не идёт ли игра у аккаунтов списка
    /// (кроме того, что в клиенте: про него всё знает сам клиент). Нужен API-ключ.
    ///
    /// Ключ разработчика живёт сутки. Когда он истёк, говорим об этом (один раз): иначе
    /// «в игре» и поражения просто пропадают, и непонятно почему.
    async fn watch_live_games(self) {
        let mut last: Vec<(AccountId, LiveGame)> = Vec::new();
        let mut puuids = ApiPuuids::new();
        let mut key_reported = false;
        tokio::time::sleep(LIVE_FIRST_POLL).await;
        loop {
            let (now, error) = self.live_games(&mut puuids).await;
            if now != last {
                self.events.send(Event::LiveGames(now.clone()));
                last = now;
            }
            match error {
                None => key_reported = false,
                // Riot отвечает так и на один недоступный раздел — проверяем сам ключ.
                Some(AppError::InvalidApiKey) if !key_reported => {
                    if self.check_api_key(None).await == Err(AppError::InvalidApiKey) {
                        key_reported = true;
                        self.events.send(Event::ApiKeyExpired);
                    }
                }
                Some(_) => {}
            }
            tokio::time::sleep(LIVE_POLL_INTERVAL).await;
        }
    }

    /// Кто сейчас в игре и что помешало спросить обо всех.
    async fn live_games(&self, puuids: &mut ApiPuuids) -> (Vec<(AccountId, LiveGame)>, Option<AppError>) {
        if !self.riot.has_api_key() {
            return (Vec::new(), None);
        }
        let accounts = match self.with_storage(|s| s.list_accounts()).await {
            Ok(accounts) => accounts,
            Err(error) => return (Vec::new(), Some(error)),
        };
        let client = match self.lcu.status().await {
            LcuStatus::Connected { region, riot_id, puuid } => Some((region, riot_id, puuid)),
            _ => None,
        };
        let in_client = |account: &Account| {
            client.as_ref().is_some_and(|(region, riot_id, lcu_puuid)| is_same_account(account, *region, riot_id, lcu_puuid))
        };
        let (games, error) = games_in_progress(
            accounts.iter().filter(|account| !in_client(account)).collect(),
            puuids,
            |account| async move { self.riot.account_by_riot_id(&account.riot_id, account.region).await.map(|a| a.puuid) },
            |puuid, region| async move { self.riot.active_game(&puuid, region).await },
        )
        .await;
        let mut live = Vec::new();
        for (account, puuid, game) in games {
            let champion_id = game
                .participants
                .iter()
                .find(|p| p.puuid.as_deref() == Some(puuid.as_str()))
                .map_or(0, |p| p.champion_id);
            let champion = match self.champion_names().await {
                Ok(names) => names.get(&champion_id).cloned().unwrap_or_default(),
                Err(_) => String::new(),
            };
            live.push((
                account.id,
                LiveGame {
                    game_id: game.game_id,
                    queue_id: game.game_queue_config_id,
                    champion_id,
                    champion,
                    position: String::new(),
                    // Пока идёт загрузка, времени начала ещё нет.
                    started_at: if game.game_start_time > 0 { game.game_start_time / 1000 } else { unix_now() },
                },
            ));
        }
        (live, error)
    }

    /// Спрашивает у клиента этап и состав лобби. Данные самих игроков загружают отдельные
    /// задачи (см. [`Self::run_lobby_job`]).
    async fn poll_lobby(&self, cache: &mut LobbyCache) {
        let raw_phase = match self.lcu.gameflow_phase().await {
            Ok(phase) => {
                cache.failures = 0;
                Some(phase)
            }
            Err(AppError::LcuNotRunning) => return cache.forget_client(),
            // Клиент разово не ответил. Одна ошибка — не конец лобби: несколько опросов
            // подряд показываем прежнее состояние.
            Err(_) if cache.phase != LobbyPhase::NoClient && cache.failures < LOBBY_MAX_FAILURES => {
                cache.failures += 1;
                return;
            }
            // Не отвечает долго или только запускается — «ничего не происходит».
            Err(_) => None,
        };
        cache.enter(raw_phase.as_deref());
        cache.problem = None;
        if !cache.phase.is_active() {
            return;
        }
        if cache.my_puuid.is_none() {
            cache.my_puuid = self.lcu.current_summoner().await.ok().map(|s| s.puuid);
        }
        if cache.champions.is_empty() {
            cache.champions = self.champion_names_soon().await;
        }
        match cache.phase {
            LobbyPhase::Party | LobbyPhase::Queue => {
                // Не ответил — остаётся прежний состав.
                if let Ok(Some(lobby)) = self.lcu.lobby().await {
                    cache.queue_id = lobby.game_config.and_then(|config| config.queue_id).unwrap_or(0);
                    cache.players = lobby
                        .members
                        .into_iter()
                        .filter(|m| !m.puuid.is_empty())
                        .map(|m| LobbyPlayer::new(m.puuid))
                        .collect();
                }
            }
            LobbyPhase::ChampSelect => self.poll_champ_select(cache).await,
            LobbyPhase::InGame if cache.game_running => self.poll_game(cache).await,
            // На экране итогов состав уже не меняется.
            LobbyPhase::InGame | LobbyPhase::Idle | LobbyPhase::NoClient => {}
        }
    }

    /// Выбор чемпионов: своя команда — из сессии и из чата (в соло/дуо имена есть только там).
    async fn poll_champ_select(&self, cache: &mut LobbyCache) {
        match self.chat_participants(cache).await {
            Ok(chat) => cache.chat = chat,
            // Чьи имена уже знаем, те остаются.
            Err(error) => cache.problem = Some(error),
        }
        let session = self.lcu.champ_select_session().await.ok().flatten();
        if let Some(queue_id) = session.as_ref().and_then(|s| s.queue_id).filter(|id| *id > 0) {
            cache.queue_id = queue_id;
        }
        // Сессия разово не ответила — не теряем уже известные линии и чемпионов.
        if session.is_some() || cache.players.is_empty() {
            cache.players = lobby::champ_select_players(&cache.chat, session.as_ref(), cache.my_puuid.as_deref());
        }
    }

    /// Идёт игра: какая она и кто в обеих командах. Спрашиваем, пока не узнаем всех.
    async fn poll_game(&self, cache: &mut LobbyCache) {
        let Some(my_puuid) = cache.my_puuid.clone() else { return };
        if !cache.wants_session() {
            return;
        }
        let Ok(Some(session)) = self.lcu.gameflow_session().await else { return };
        if cache.live.is_none() {
            cache.live = LiveGame::from_session(&session, &my_puuid, &cache.champions, unix_now());
            if let Some(game) = cache.live.as_ref().filter(|g| !g.position.is_empty()) {
                let mut positions = self.positions.lock().unwrap_or_else(PoisonError::into_inner);
                positions.insert(game.game_id, game.position.clone());
            }
        }
        if session.game_data.queue.id > 0 {
            cache.queue_id = session.game_data.queue.id;
        }
        if let Some((mine, enemies)) = lobby::game_teams(&session.game_data, &my_puuid) {
            cache.set_teams(mine, enemies);
        }
    }

    /// Загружает одну часть данных об игроке и кладёт её в `self.lobby` — это сразу будит
    /// `watch_lobby`, и окно показывает новое, не дожидаясь остальных игроков.
    async fn run_lobby_job(self, job: Job) {
        match job {
            Job::Profile { puuid, is_self } => {
                let _slot = self.lobby_slots.acquire().await;
                let result = self.player_profile(&puuid, is_self).await;
                let result = result.inspect_err(|e| debug!(error = %e, "профиль игрока лобби не загрузился"));
                self.lobby.finish(&puuid, |data| data.profile.finish(result, Instant::now()));
            }
            Job::History { puuid } => {
                let _slot = self.lobby_slots.acquire().await;
                let result = self.lcu.recent_matches(&puuid).await;
                let result = result.inspect_err(|e| debug!(error = %e, "игры игрока лобби не загрузились"));
                self.lobby.finish(&puuid, |data| data.matches.finish(result, Instant::now()));
            }
            // Пропуск не берём: из-за лимита запросов Riot API ответа можно ждать долго.
            Job::FullRanks { puuid, riot_id } => {
                let result = self.api_ranks_of(&riot_id).await;
                self.lobby.finish(&puuid, |data| {
                    // О повторных сбоях молчим: без сети или с истёкшим ключом их будет много.
                    if let Err(error) = &result
                        && !data.full_ranks.failing()
                    {
                        warn!(%error, "поражения игрока лобби из Riot API не загрузились");
                    }
                    data.full_ranks.finish(result, Instant::now());
                });
            }
            Job::Meetings(asked) => {
                let ids: Vec<RiotId> = asked.iter().map(|(_, id)| id.clone()).collect();
                let since = unix_now() - lobby::MET_DAYS * 86_400;
                let found = self.with_storage(move |s| s.meetings(&ids, since)).await;
                let found = found.inspect_err(|e| debug!(error = %e, "прошлые встречи не загрузились"));
                self.lobby.finish_meetings(&asked, &found, Instant::now());
            }
        }
    }

    /// Участники чатов Riot Client. Порт и токен читаем из аргументов LeagueClientUx.exe
    /// один раз и запоминаем; при любой ошибке забываем — в следующий раз прочитаем заново
    /// (клиент могли перезапустить).
    async fn chat_participants(&self, cache: &mut LobbyCache) -> AppResult<Vec<ChatParticipant>> {
        if cache.riot_client.is_none() {
            cache.riot_client = Some(blocking(riot_client::read_auth).await?);
        }
        let Some(auth) = &cache.riot_client else {
            return Err(AppError::LcuNotRunning);
        };
        let result = self.lcu.chat_participants(auth).await;
        if result.is_err() {
            cache.riot_client = None;
        }
        result
    }

    /// Ранги игрока с сервера клиента — через Riot API (2 запроса). Ищем по Riot ID:
    /// PUUID клиента League для Riot API не годится, там он другой.
    async fn api_ranks_of(&self, id: &RiotId) -> AppResult<RankedQueues> {
        let region = self.lcu.region().await?;
        let account = self.riot.account_by_riot_id(id, region).await?;
        self.riot.ranked_by_puuid(&account.puuid, region).await
    }

    /// Riot ID, уровень, иконка и ранги игрока — из клиента League. `is_self` — это аккаунт,
    /// в который выполнен вход.
    async fn player_profile(&self, puuid: &str, is_self: bool) -> AppResult<(Option<RiotId>, PlayerProfile)> {
        // try_join! отправляет оба запроса сразу и возвращает первую же ошибку.
        let (summoner, ranked) =
            tokio::try_join!(self.lcu.summoner_by_puuid(puuid), self.lcu.ranked_of(puuid, is_self))?;
        Ok((
            lobby::riot_id(&summoner.game_name, &summoner.tag_line),
            PlayerProfile {
                profile_icon_id: summoner.profile_icon_id,
                summoner_level: summoner.summoner_level,
                ranked,
            },
        ))
    }

    // ----- Clash -----------------------------------------------------------------

    /// Следит за турниром Clash аккаунта из клиента: команда, текущий соперник, ранги.
    async fn watch_clash(self) {
        let mut cache = ClashCache::default();
        let mut last: Option<ClashState> = None;
        // Расписание турниров: когда загружено и что ответил клиент.
        let mut schedule: Option<(Instant, Vec<crate::lcu::models::LcuClashTournament>)> = None;
        let mut ticker = tokio::time::interval(CLASH_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let mut state = self.poll_clash(&mut cache).await;
            if state.phase == ClashPhase::NoClient {
                schedule = None; // клиент закрыли — при следующем запуске загрузим заново
            } else {
                if schedule.as_ref().is_none_or(|(at, _)| at.elapsed() >= CLASH_SCHEDULE_INTERVAL) {
                    match self.lcu.clash_tournaments().await {
                        Ok(list) => schedule = Some((Instant::now(), list)),
                        Err(e) => debug!(error = %e, "расписание Clash не загрузилось"),
                    }
                }
                if let Some((_, list)) = &schedule {
                    state.schedule = clash::schedule(list, &cache.registered, unix_now());
                }
            }
            if last.as_ref() != Some(&state) {
                debug!(phase = ?state.phase, round = ?state.round, "clash");
                self.events.send(Event::Clash(state.clone()));
                last = Some(state);
            }
        }
    }

    async fn poll_clash(&self, cache: &mut ClashCache) -> ClashState {
        let summaries = match self.lcu.clash_summary().await {
            Ok(list) => list,
            Err(AppError::LcuNotRunning) => {
                *cache = ClashCache::default();
                return ClashState::default();
            }
            // Клиент ещё загружается или Clash выключен на сервере.
            Err(e) => {
                return ClashState {
                    phase: ClashPhase::Idle,
                    problem: Some(e),
                    ..ClashState::default()
                };
            }
        };
        // Клиент перечисляет здесь и турниры без команды (rosterId пустой, bracketId -1 —
        // проверено на живом клиенте) — «вы в команде» только там, где команда есть.
        cache.registered = summaries
            .iter()
            .filter(|s| s.roster().is_some())
            .map(|s| s.tournament_id)
            .collect();
        let Some(summary) = clash::current_tournament(&summaries).cloned() else {
            cache.players.clear();
            cache.scouted.clear();
            return ClashState {
                phase: ClashPhase::NotRegistered,
                ..ClashState::default()
            };
        };
        // Другой турнир — ранги и разведку загрузим заново.
        if cache.tournament_id != summary.tournament_id {
            *cache = ClashCache {
                tournament_id: summary.tournament_id,
                registered: std::mem::take(&mut cache.registered),
                ..ClashCache::default()
            };
        }
        if cache.my_puuid.is_none() {
            cache.my_puuid = self.lcu.current_summoner().await.ok().map(|s| s.puuid);
        }
        if cache.champions.is_empty() {
            cache.champions = self.champion_names_soon().await;
        }
        // Линии чемпионов — чтобы угадать роли соперника (у него в Clash все «любая»).
        if cache.positions.is_empty()
            && let Ok(raw) = self.lcu.champion_positions().await
        {
            cache.positions = clash::champion_positions(raw);
        }

        let mut state = ClashState {
            phase: ClashPhase::from_lcu(&summary.state),
            ..ClashState::default()
        };
        let my_roster = summary.roster().unwrap_or(0);
        if my_roster > 0 {
            match self.clash_team(my_roster, cache).await {
                Ok(team) => state.team = team,
                Err(e) => state.problem = Some(e),
            }
        }
        if summary.bracket_id > 0 {
            match self.lcu.clash_bracket(summary.bracket_id).await {
                Ok(Some(bracket)) => {
                    let next = clash::next_match(&bracket, my_roster);
                    state.bracket_size = bracket.size;
                    state.round = next.round;
                    state.round_start = next.start;
                    state.wins = next.wins;
                    state.losses = next.losses;
                    state.opponent_pending = next.round.is_some() && next.opponent.is_none();
                    if let Some(opponent) = next.opponent {
                        match self.clash_team(opponent, cache).await {
                            Ok(team) => state.opponent = team,
                            Err(e) => state.problem = Some(e),
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => state.problem = Some(e),
            }
        }
        state
    }

    /// Команда с Riot ID, рангами и разведкой игроков (из кэша, если уже загружали).
    async fn clash_team(&self, roster_id: i64, cache: &mut ClashCache) -> AppResult<Option<ClashTeam>> {
        let Some(roster) = self.lcu.clash_roster(roster_id).await? else {
            return Ok(None);
        };
        let mut players = Vec::new();
        for member in &roster.members {
            let mut player = match cache.players.get(&member.summoner_id) {
                Some(known) => known.clone(),
                None => match self.clash_player(member.summoner_id).await {
                    Ok(player) => {
                        cache.players.insert(member.summoner_id, player.clone());
                        player
                    }
                    // Временная ошибка — покажем без имени, попробуем на следующем опросе.
                    Err(e) => {
                        debug!(error = %e, "игрок Clash не загрузился");
                        ClashPlayer {
                            summoner_id: member.summoner_id,
                            ..ClashPlayer::default()
                        }
                    }
                },
            };
            // Позиции и капитан могут меняться до начала раунда — берём свежие.
            player.position = clash::position(&member.position);
            player.is_captain = member.summoner_id == roster.captain_summoner_id;
            player.is_self = !player.puuid.is_empty() && cache.my_puuid.as_deref() == Some(player.puuid.as_str());
            players.push(player);
        }
        // Разведка — одним запросом для тех, у кого её ещё нет.
        let missing: Vec<String> = players
            .iter()
            .filter(|p| !p.puuid.is_empty() && !cache.scouted.contains(&p.summoner_id))
            .map(|p| p.puuid.clone())
            .collect();
        if !missing.is_empty() {
            match self.lcu.clash_scouting(&missing).await {
                Ok(list) => {
                    for scouting in list {
                        let mut champions = clash::scout_champions(&scouting, &cache.champions, &cache.positions);
                        for champion in &mut champions {
                            champion.main_position = self.main_position(champion.champion_id, cache).await;
                        }
                        cache.scouted.insert(scouting.player_id);
                        if let Some(known) = cache.players.get_mut(&scouting.player_id) {
                            known.champions = champions;
                        }
                    }
                }
                Err(e) => debug!(error = %e, "разведка Clash не загрузилась"),
            }
        }
        for player in &mut players {
            if let Some(known) = cache.players.get(&player.summoner_id) {
                player.champions = known.champions.clone();
            }
        }
        players.sort_by_key(|p| clash::position_order(p.position));
        Ok(Some(ClashTeam {
            roster_id,
            name: roster.name,
            short_name: roster.short_name,
            players,
        }))
    }

    /// Прошлые игры игрока в Clash из четырёх источников сразу (см. [`ClashHistory`]):
    /// Riot API — старые игры, история клиента League — свежие, итоги команды — сегодняшние
    /// раунды, архив программы — всё, что она видела у аккаунтов списка. Игроки Clash — с
    /// сервера клиента, поэтому сервер берём у него.
    async fn clash_history(&self, request: &HistoryRequest) -> AppResult<ClashHistory> {
        let region = self.lcu.region().await?;
        // Четыре запроса независимы — идут одновременно.
        let via_api = async {
            if !self.riot.has_api_key() {
                return None;
            }
            let games = async {
                // PUUID клиента League и Riot API разные — ищем игрока по Riot ID.
                let account = self.riot.account_by_riot_id(&request.riot_id, region).await?;
                self.riot.clash_matches(&account.puuid, region, clash::HISTORY_GAMES).await
            };
            Some(games.await)
        };
        let via_client = async {
            if request.puuid.is_empty() {
                return Ok(Vec::new());
            }
            self.lcu.clash_matches(&request.puuid).await
        };
        let today = async {
            match self.lcu.clash_roster_stats(request.roster_id).await {
                Ok(Some(stats)) => clash::roster_games(&stats, request.summoner_id),
                Ok(None) => Vec::new(),
                Err(e) => {
                    debug!(error = %e, "итоги команды Clash не загрузились");
                    Vec::new()
                }
            }
        };
        let archived = async {
            let (riot_id, puuid) = (request.riot_id.clone(), request.puuid.clone());
            let games = self.with_storage(move |s| {
                let accounts = s.list_accounts()?;
                let account = accounts.iter().filter(|a| a.region == region).find(|a| {
                    a.lcu_puuid.as_ref() == Some(&puuid) || same_riot_id(&a.riot_id, &riot_id)
                });
                account.map_or(Ok(Vec::new()), |a| s.archived_matches(a.id, None))
            });
            let mut games = games.await.unwrap_or_default();
            games.retain(|g| clash::CLASH_QUEUES.contains(&g.queue_id));
            games
        };
        let (api, client, today, archived) = tokio::join!(via_api, via_client, today, archived);

        let (api_games, api_problem) = match api {
            Some(Ok(games)) => (Some(games), None),
            Some(Err(e)) => (None, Some(e)),
            None => (None, None),
        };
        let client_games = match client {
            Ok(games) => games,
            // Ни API, ни клиент не ответили, и своих записей нет — показывать нечего, кроме ошибки.
            Err(e) if api_games.is_none() && today.is_empty() && archived.is_empty() => {
                return Err(api_problem.unwrap_or(e));
            }
            Err(e) => {
                debug!(error = %e, "история клиента для Clash не загрузилась");
                Vec::new()
            }
        };
        let from_api = api_games.is_some();
        // Подробные источники первыми: при совпадении игры остаётся их запись.
        let mut games = clash::merge_history(
            vec![api_games.unwrap_or_default(), client_games, archived, today],
            clash::HISTORY_SHOWN,
        );
        self.fill_champion_names(games.iter_mut().map(|m| &mut m.me)).await;
        Ok(ClashHistory {
            games,
            from_api,
            api_problem,
        })
    }

    /// Основная линия чемпиона — из кэша или одним запросом к клиенту.
    async fn main_position(&self, champion_id: i32, cache: &mut ClashCache) -> Option<lobby::Position> {
        if let Some(known) = cache.main_positions.get(&champion_id) {
            return *known;
        }
        match self.lcu.champion_main_position(champion_id).await {
            Ok(main) => {
                let main = main.as_deref().and_then(clash::position);
                cache.main_positions.insert(champion_id, main);
                main
            }
            // Ошибку не запоминаем — спросим снова со следующей разведкой.
            Err(e) => {
                debug!(error = %e, champion_id, "основная линия чемпиона не загрузилась");
                None
            }
        }
    }

    async fn clash_player(&self, summoner_id: u64) -> AppResult<ClashPlayer> {
        let summoner = self.lcu.summoner_by_id(summoner_id).await?;
        let mut ranked = self.lcu.ranked_by_puuid(&summoner.puuid).await?;
        let riot_id = lobby::riot_id(&summoner.game_name, &summoner.tag_line);
        // Поражения клиент скрывает — с ключом берём их из Riot API, но долго не ждём.
        if ranked.has_hidden_losses()
            && self.riot.has_api_key()
            && let Some(id) = &riot_id
        {
            match tokio::time::timeout(CLASH_RANKS_WAIT, self.api_ranks_of(id)).await {
                Ok(Ok(full)) => ranked = full,
                Ok(Err(e)) => warn!(error = %e, "поражения игрока Clash из Riot API не загрузились"),
                Err(_) => debug!("Riot API не ответил вовремя — игрок Clash без поражений"),
            }
        }
        Ok(ClashPlayer {
            summoner_id,
            riot_id,
            profile: Some(PlayerProfile {
                profile_icon_id: summoner.profile_icon_id,
                summoner_level: summoner.summoner_level,
                ranked,
            }),
            puuid: summoner.puuid,
            ..ClashPlayer::default()
        })
    }

    /// Раз в несколько секунд проверяет клиент League и сообщает окну об изменениях.
    /// Когда в клиенте появляется аккаунт из списка — сразу обновляет его данные.
    async fn watch_lcu(self) {
        let mut last = None;
        // interval — «тикает» каждые N секунд; первый тик сразу.
        let mut ticker = tokio::time::interval(LCU_POLL_INTERVAL);
        loop {
            ticker.tick().await;
            let status = self.lcu.status().await;
            if last.as_ref() == Some(&status) {
                continue; // ничего не изменилось — окно не беспокоим
            }
            match &status {
                LcuStatus::Connected { region, riot_id, .. } => {
                    info!(%region, %riot_id, "клиент League: выполнен вход");
                }
                LcuStatus::Loading => info!("клиент League загружается"),
                LcuStatus::NotRunning => info!("клиент League не запущен"),
            }
            self.events.send(Event::LcuStatus(status.clone()));
            if let LcuStatus::Connected { region, riot_id, puuid } = &status {
                // Отдельной задачей: обновление может ждать своей очереди, а за клиентом надо следить.
                tokio::spawn(self.clone().refresh_current_account(*region, riot_id.clone(), puuid.clone()));
            }
            last = Some(status);
        }
    }

    /// Следит, не забанен ли аккаунт, в который вошли. Пока клиент не отвечает, спрашиваем
    /// часто: с забаненным аккаунтом он может быстро закрыться.
    async fn watch_ban(self) {
        loop {
            let pause = match self.lcu.login_info(unix_now()).await {
                Ok(info) => {
                    if let Err(e) = self.save_ban(info.clone()).await {
                        warn!(error = %e, "бан не сохранился");
                    }
                    if let Err(e) = self.save_penalties(info).await {
                        warn!(error = %e, "карточка наказания не сохранилась");
                    }
                    BAN_RECHECK_INTERVAL
                }
                Err(_) => LCU_POLL_INTERVAL,
            };
            tokio::time::sleep(pause).await;
        }
    }

    /// Запомнить карточки наказаний, которые сейчас показывает клиент, если это аккаунт из списка.
    async fn save_penalties(&self, info: LoginInfo) -> AppResult<()> {
        let found = self.lcu.penalties(unix_now()).await;
        if found.is_empty() {
            return Ok(());
        }
        // Пока спрашивали, могли войти в другой аккаунт — чужую карточку не записываем.
        if self.lcu.login_info(unix_now()).await?.puuid != info.puuid {
            return Ok(());
        }
        let changed = self
            .with_storage(move |s| {
                let accounts = s.list_accounts()?;
                let Some(account) = logged_in_account(&accounts, &info) else {
                    return Ok(None);
                };
                let mut penalties = s.penalties(account.id)?;
                if !penalty::merge(&mut penalties, found) {
                    return Ok(None);
                }
                s.set_penalties(account.id, &penalties)?;
                Ok(Some((account.id, penalties)))
            })
            .await?;
        if let Some((account, penalties)) = changed {
            info!(account, count = penalties.len(), "клиент: карточка наказания");
            self.events.send(Event::PenaltiesLoaded { account, penalties });
        }
        Ok(())
    }

    /// Записать, что клиент сказал о бане, если это аккаунт из списка и что-то изменилось.
    async fn save_ban(&self, info: LoginInfo) -> AppResult<()> {
        let changed = self
            .with_storage(move |s| {
                let accounts = s.list_accounts()?;
                let Some(account) = logged_in_account(&accounts, &info) else {
                    return Ok(None);
                };
                let Some(ban) = ban::after_check(account.ban.as_ref(), info.ban) else {
                    return Ok(None);
                };
                s.set_ban(account.id, ban.as_ref())?;
                Ok(Some((account.id, ban)))
            })
            .await?;
        if let Some((id, ban)) = changed {
            info!(id, ?ban, "клиент: бан аккаунта");
            self.events.send(Event::BanChanged { id, ban });
        }
        Ok(())
    }

    /// Срок бана вышел. За это время клиент мог сообщить о новом — его не трогаем.
    async fn forget_ban(&self, id: AccountId) {
        let result = self
            .with_storage(move |s| {
                let known = s.get_account(id)?.ban;
                if known.is_some_and(|ban| !ban.is_active(unix_now())) {
                    s.set_ban(id, None)?;
                }
                Ok(())
            })
            .await;
        if let Err(e) = result {
            warn!(id, error = %e, "закончившийся бан не убран");
        }
    }

    /// Запись списка об аккаунте, который открыт в клиенте; `None` — его в списке нет.
    async fn listed(&self, region: Region, riot_id: &RiotId, puuid: &str) -> AppResult<Option<Account>> {
        let accounts = self.with_storage(|s| s.list_accounts()).await?;
        Ok(accounts.into_iter().find(|a| is_same_account(a, region, riot_id, puuid)))
    }

    /// Аккаунт, в который вошли в клиенте, есть в списке? Тогда обновляем его. Нет — просто
    /// запоминаем его ранг, чтобы считать сессию.
    async fn refresh_current_account(self, region: Region, riot_id: RiotId, puuid: String) {
        let listed = self.listed(region, &riot_id, &puuid).await;
        match listed {
            Ok(Some(account)) => {
                self.refresh(vec![account.id]).await;
                self.send_inventory(account.id).await;
            }
            Ok(None) => self.meet_guest().await,
            Err(e) => warn!(error = %e, "не удалось узнать, есть ли аккаунт из клиента в списке"),
        }
    }

    /// Первые данные аккаунта из клиента, которого нет в списке.
    async fn meet_guest(self) {
        for pause in GUEST_RETRIES {
            tokio::time::sleep(pause).await;
            // За время паузы могли выйти, сменить аккаунт или добавить его в список.
            let LcuStatus::Connected { region, riot_id, puuid } = self.lcu.status().await else {
                return;
            };
            if !matches!(self.listed(region, &riot_id, &puuid).await, Ok(None)) {
                return;
            }
            match self.refresh_guest(region, &riot_id, &puuid).await {
                Ok(_) => return,
                Err(e) => debug!(error = %e, "аккаунт не из списка: данные не загрузились"),
            }
        }
    }

    /// Обновляет аккаунт из клиента, которого нет в списке. В базу ничего не пишет.
    async fn refresh_guest(&self, region: Region, riot_id: &RiotId, puuid: &str) -> AppResult<Account> {
        let target = Target {
            riot_id,
            region,
            puuid: None,
            lcu_puuid: Some(puuid),
            known_matches: &[],
            old_level: None,
        };
        let mut snapshot = self.fetch_via_lcu(&target).await?;
        self.name_champions(&mut snapshot).await;
        let account = self
            .guests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record(snapshot, unix_now());
        self.events.send(Event::GuestRefreshed(account.clone()));
        Ok(account)
    }

    /// Свежий инвентарь аккаунта из клиента (он же сохраняется в базе) — в окно:
    /// так «Коллекция» знает, что есть на аккаунте, даже если «Профиль» не открывали.
    async fn send_inventory(&self, id: AccountId) {
        let inventory = self.inventory(id).await;
        self.events.send(Event::InventoryLoaded { account: id, inventory });
    }

    /// Сохранённые инвентари всех аккаунтов (окно «Коллекция»).
    async fn inventories(&self) -> Vec<(AccountId, Inventory)> {
        let rows = self
            .with_storage(|s| s.settings_with_prefix("inventory_"))
            .await
            .unwrap_or_default();
        rows.into_iter()
            .filter_map(|(key, json)| {
                let id: AccountId = key.strip_prefix("inventory_")?.parse().ok()?;
                Some((id, serde_json::from_str(&json).ok()?))
            })
            .collect()
    }

    /// Обновляет аккаунт, который открыт в клиенте: из списка — как обычно, не из списка — только
    /// в памяти. Возвращает его свежие данные.
    async fn refresh_in_client(&self, region: Region, riot_id: &RiotId, puuid: &str) -> AppResult<Account> {
        let Some(account) = self.listed(region, riot_id, puuid).await? else {
            return self.refresh_guest(region, riot_id, puuid).await;
        };
        self.refresh(vec![account.id]).await;
        self.with_storage(move |s| s.get_account(account.id)).await
    }

    /// После игры обновляет аккаунт, в который выполнен вход: окно покажет новые LP и игру.
    /// Клиенту нужно несколько секунд, чтобы получить LP и записать игру в историю, поэтому
    /// пробуем несколько раз, пока что-нибудь не изменится.
    async fn refresh_after_game(&self) {
        let LcuStatus::Connected { region, riot_id, puuid } = self.lcu.status().await else {
            return;
        };
        let before = match self.listed(region, &riot_id, &puuid).await {
            Ok(Some(account)) => Some(account),
            Ok(None) => self.guests.lock().unwrap_or_else(PoisonError::into_inner).get(&puuid).cloned(),
            Err(_) => return,
        };
        for delay in AFTER_GAME_RETRIES {
            tokio::time::sleep(delay).await;
            // За время паузы могли войти в другой аккаунт, а этот — добавить в список или удалить.
            match self.lcu.status().await {
                LcuStatus::Connected { puuid: now, .. } if now != puuid => return,
                LcuStatus::Connected { .. } => {}
                // Клиент перезапускается — посмотрим ещё раз позже.
                LcuStatus::NotRunning | LcuStatus::Loading => continue,
            }
            match self.refresh_in_client(region, &riot_id, &puuid).await {
                Ok(after) if before.as_ref().is_none_or(|before| game_recorded(before, &after)) => {
                    // После игры меняются и валюта, и ограничения — обновим и инвентарь.
                    if after.id != GUEST_ID {
                        self.send_inventory(after.id).await;
                    }
                    return;
                }
                Ok(_) => debug!("клиент ещё не записал игру или новые LP — попробую ещё раз"),
                Err(e) => debug!(error = %e, "после игры аккаунт не обновился"),
            }
        }
    }

    /// Работа с базой и хранилищем паролей (блокирующая — поэтому через `blocking`).
    async fn with_storage<T, F>(&self, f: F) -> AppResult<T>
    where
        F: FnOnce(&mut Storage) -> AppResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let storage = Arc::clone(&self.storage);
        blocking(move || {
            // lock() вернёт Err, только если другой поток запаниковал, держа замок.
            // Данные при этом целы (SQLite сам откатывает незавершённые транзакции),
            // поэтому не падаем, а берём их (into_inner).
            let mut storage = storage.lock().unwrap_or_else(PoisonError::into_inner);
            f(&mut storage)
        })
        .await
    }

    /// Каждая команда выполняется отдельной задачей: долгое «Обновить все»
    /// не задерживает, например, копирование пароля.
    fn handle(&self, command: Command) {
        // Настройки меняют быстрыми щелчками, а задачи могут обогнать друг друга. Поэтому такие
        // команды выполняем сразу, по порядку; в базу настройки запишет задача.
        match &command {
            Command::SetDraft(settings) => self.draft.set(DraftSettings::clone(settings)),
            Command::SkipBan(skipped) => self.draft.skip(*skipped),
            Command::SetAutoAccept(enabled) => {
                info!(enabled, "автопринятие игры");
                self.auto_accept.store(*enabled, Ordering::SeqCst);
            }
            Command::SetUpdateCheck(enabled) => self.update_check.store(*enabled, Ordering::SeqCst),
            _ => {}
        }
        // Задача может жить дольше этого вызова, поэтому ей нужна СВОЯ копия
        // worker (`move`), а не ссылка на self — иначе компилятор не пропустит.
        let worker = self.clone();
        tokio::spawn(async move {
            match command {
                Command::AddAccount { input, credentials } => {
                    worker.add_account(input, credentials).await
                }
                Command::UpdateAccount {
                    id,
                    input,
                    login,
                    password,
                    ban,
                } => worker.update_account(id, input, login, password, ban).await,
                Command::ForgetBan(id) => worker.forget_ban(id).await,
                Command::DeleteAccount(id) => worker.delete_account(id).await,
                Command::RefreshAccount(id) => {
                    worker.refresh(vec![id]).await;
                }
                Command::RefreshAll => worker.refresh_all().await,
                Command::CopyCredential { id, kind } => worker.copy_credential(id, kind).await,
                Command::StartLogin(id) => worker.start_login(id).await,
                Command::LoadImage(key) => match worker.images.load(key).await {
                    Ok(bytes) => worker.events.send(Event::ImageLoaded { key, bytes }),
                    Err(error) => {
                        warn!(?key, %error, "картинка не загрузилась");
                        worker.events.send(Event::ImageFailed(key));
                    }
                },
                Command::SetLeagueDir(dir) => {
                    let result = worker.set_league_dir(dir).await;
                    worker.events.send(Event::LeagueDirSaved(result));
                }
                Command::CheckApiKey(candidate) => {
                    let result = worker.check_api_key(candidate).await;
                    worker.events.send(Event::ApiKeyChecked(result));
                }
                Command::SaveApiKey(raw) => {
                    let result = worker.save_api_key(raw).await;
                    worker.events.send(Event::ApiKeySaved(result));
                }
                Command::DeleteApiKey => {
                    let result = worker.delete_api_key().await;
                    worker.events.send(Event::ApiKeyDeleted(result));
                }
                Command::ExportAccounts(path) => {
                    let result = worker.export_accounts(path).await;
                    worker.events.send(Event::Exported(result));
                }
                Command::ImportAccounts(path) => worker.import_accounts(path).await,
                Command::ExportVault { path, password } => {
                    let result = worker.export_vault(path, password).await;
                    worker.events.send(Event::Exported(result));
                }
                Command::ImportVault { path, password } => worker.import_vault(path, password).await,
                Command::LoadMatch { account, match_id } => {
                    let result = worker.load_match(account, &match_id).await;
                    if let Err(error) = &result {
                        warn!(%match_id, %error, "подробности игры не загрузились");
                    }
                    worker.events.send(Event::MatchLoaded { match_id, result });
                }
                Command::LoadGames(account) => {
                    let result = worker.with_storage(move |s| s.archived_matches(account, None)).await;
                    worker.events.send(Event::GamesLoaded { account, result });
                }
                Command::LoadPlayers(account) => {
                    let result = worker.with_storage(move |s| s.archived_players(account)).await;
                    worker.events.send(Event::PlayersLoaded { account, result });
                }
                Command::LoadHistory(account) => worker.load_history(account).await,
                Command::StopHistory(account) => {
                    worker.stop_history(account);
                }
                Command::LoadInventory(account) => worker.send_inventory(account).await,
                Command::LoadPenalties(account) => {
                    let penalties = worker.with_storage(move |s| s.penalties(account)).await.unwrap_or_default();
                    worker.events.send(Event::PenaltiesLoaded { account, penalties });
                }
                Command::LoadInventories => {
                    let list = worker.inventories().await;
                    worker.events.send(Event::Inventories(list));
                }
                Command::LoadRanks { account, match_id, players } => {
                    let result = worker.player_ranks(account, players).await;
                    if let Err(error) = &result {
                        debug!(%match_id, %error, "ранги игроков не загрузились");
                    }
                    worker.events.send(Event::RanksLoaded { match_id, result });
                }
                Command::LoadClashHistory(request) => {
                    let result = worker.clash_history(&request).await;
                    if let Err(error) = &result {
                        debug!(riot_id = %request.riot_id, %error, "прошлые Clash не загрузились");
                    }
                    worker.events.send(Event::ClashHistoryLoaded {
                        riot_id: request.riot_id,
                        result,
                    });
                }
                Command::CheckUpdate => worker.check_update(true).await,
                Command::InstallUpdate(info) => worker.install_update(info).await,
                Command::SetUpdateCheck(_) => worker.save_flag(UPDATE_CHECK_SETTING, &worker.update_check).await,
                Command::DismissWhatsNew => worker.dismiss_whats_new().await,
                Command::SetAutoAccept(_) => worker.save_flag(AUTO_ACCEPT_SETTING, &worker.auto_accept).await,
                Command::SetDraft(_) => worker.save_draft().await,
                Command::SkipBan(_) => {} // уже выполнена
                Command::LoadChampions => {
                    let result = worker.images.champions().await;
                    if let Err(error) = &result {
                        warn!(%error, "список чемпионов не загрузился");
                    }
                    worker.events.send(Event::ChampionsLoaded(result));
                }
                Command::SetHelloLock(enabled) => {
                    let result = worker.set_hello_lock(enabled).await;
                    worker.events.send(Event::HelloLockSaved(result));
                }
                Command::LoadSkins => {
                    let result = crate::wallpapers::load().await;
                    match &result {
                        // Адреса артов — в кэш картинок: окно будет просить их по id образа.
                        Ok(skins) => worker.images.set_skin_urls(
                            skins.iter().filter_map(|s| Some((s.id, s.splash_url.clone()?))).collect(),
                        ),
                        Err(error) => warn!(%error, "каталог образов не загрузился"),
                    }
                    worker.events.send(Event::SkinsLoaded(result));
                }
                Command::SetBackground { skin_id } => {
                    let result = worker.lcu.set_background_skin(skin_id).await;
                    worker.events.send(Event::BackgroundSet(result));
                }
            }
        });
    }

    // ----- Экспорт и импорт списка ------------------------------------------

    /// Список из базы → файл JSON (только несекретное, см. transfer.rs).
    async fn export_accounts(&self, path: PathBuf) -> AppResult<usize> {
        let accounts = self.with_storage(|s| s.list_accounts()).await?;
        let json = transfer::export_json(&accounts, unix_now());
        write_replacing(&path, json.as_ref()).await?;
        info!(count = accounts.len(), "список аккаунтов экспортирован");
        Ok(accounts.len())
    }

    /// Полная копия: список с логинами и паролями → зашифрованный файл (см. vault.rs).
    async fn export_vault(&self, path: PathBuf, password: Secret) -> AppResult<usize> {
        vault::check_password(password.expose())?;
        self.confirm_user("LoL Account Manager: сохранить копию с паролями").await?;
        let text = self
            .with_storage(move |s| {
                let mut entries = Vec::new();
                for account in s.list_accounts()? {
                    let credentials = s.credentials(account.id)?;
                    entries.push((account, credentials));
                }
                // Шифрование намеренно медленное (Argon2) — оно уже в блокирующем потоке.
                let text = vault::seal(&entries, password.expose(), unix_now())?;
                Ok((text, entries.len()))
            })
            .await?;
        let (text, count) = text;
        write_replacing(&path, text.as_ref()).await?;
        info!(count, "зашифрованная копия сохранена");
        Ok(count)
    }

    /// Зашифрованная копия → новые аккаунты вместе с логинами и паролями. Аккаунты,
    /// которые уже есть в списке, пропускаются целиком (их логины и пароли не трогаем).
    async fn import_vault(&self, path: PathBuf, password: Secret) {
        let result: AppResult<(ImportReport, Vec<AccountId>)> = async {
            if tokio::fs::metadata(&path).await?.len() > transfer::MAX_IMPORT_BYTES {
                return Err(AppError::ImportTooLarge);
            }
            let bytes = tokio::fs::read(&path).await?;
            self.with_storage(move |s| {
                let plan = vault::open(&bytes, password.expose())?;
                let (mut added, mut duplicates) = (Vec::new(), 0);
                for entry in plan.entries {
                    match add_imported(s, &entry.input, entry.credentials, entry.ban) {
                        Ok(id) => added.push(id),
                        Err(AppError::DuplicateAccount) => duplicates += 1,
                        Err(e) => return Err(e),
                    }
                }
                let report = ImportReport {
                    added: added.len(),
                    duplicates,
                    invalid: plan.invalid,
                };
                Ok((report, added))
            })
            .await
        }
        .await;
        // Что бы ни случилось — показываем то, что успело добавиться.
        self.reload_accounts().await;
        match result {
            Ok((report, added)) => {
                info!(?report, "аккаунты восстановлены из зашифрованной копии");
                self.events.send(Event::Imported(Ok(report)));
                if !added.is_empty() {
                    self.refresh(added).await;
                }
            }
            Err(error) => self.events.send(Event::Imported(Err(error))),
        }
    }

    /// Файл → новые аккаунты (без логинов и паролей). Уже существующие пропускаются.
    /// Добавленные сразу ставим на обновление: ранги и игры загрузятся сами.
    async fn import_accounts(&self, path: PathBuf) {
        let result: AppResult<(ImportReport, Vec<AccountId>)> = async {
            if tokio::fs::metadata(&path).await?.len() > transfer::MAX_IMPORT_BYTES {
                return Err(AppError::ImportTooLarge);
            }
            let bytes = tokio::fs::read(&path).await?;
            let plan = transfer::parse_import(&bytes)?;
            let invalid = plan.invalid;
            let (added, duplicates) = self
                .with_storage(move |s| {
                    let (mut added, mut duplicates) = (Vec::new(), 0);
                    for entry in plan.accounts {
                        match add_imported(s, &entry.input, Credentials::default(), entry.ban) {
                            Ok(id) => added.push(id),
                            Err(AppError::DuplicateAccount) => duplicates += 1,
                            Err(e) => return Err(e),
                        }
                    }
                    Ok((added, duplicates))
                })
                .await?;
            let report = ImportReport {
                added: added.len(),
                duplicates,
                invalid,
            };
            Ok((report, added))
        }
        .await;

        match result {
            Ok((report, added)) => {
                info!(?report, "список аккаунтов импортирован");
                self.reload_accounts().await;
                self.events.send(Event::Imported(Ok(report)));
                if !added.is_empty() {
                    self.refresh(added).await;
                }
            }
            Err(error) => {
                // Импорт мог прерваться на середине — показываем то, что успело добавиться.
                self.reload_accounts().await;
                self.events.send(Event::Imported(Err(error)));
            }
        }
    }

    // ----- Аккаунты ---------------------------------------------------------

    async fn reload_accounts(&self) {
        match self.with_storage(|s| s.list_accounts()).await {
            Ok(accounts) => self.events.send(Event::Accounts(accounts)),
            Err(e) => self.events.send(Event::Warning(e)),
        }
    }

    async fn add_account(&self, input: AccountInput, credentials: Credentials) {
        match self.try_add(input, credentials).await {
            Ok((account, fetch_error)) => {
                info!(id = account.id, "аккаунт добавлен");
                self.events.send(Event::AccountAdded {
                    account,
                    fetch_error,
                });
            }
            Err(e) => self.events.send(Event::AddFailed(e)),
        }
    }

    async fn try_add(
        &self,
        input: AccountInput,
        credentials: Credentials,
    ) -> AppResult<(Account, Option<AppError>)> {
        // 1. Сначала проверяем, есть ли такой аккаунт (через клиент League или Riot API):
        //    опечатка в Riot ID не должна превратиться в пустую карточку.
        let target = Target {
            riot_id: &input.riot_id,
            region: input.region,
            puuid: None,
            lcu_puuid: None,
            known_matches: &[],
            old_level: None,
        };
        let (snapshot, fetch_error) = match self.fetch_snapshot(&target, None).await {
            Ok(mut snapshot) => {
                self.name_champions(&mut snapshot).await;
                (Some(snapshot), None)
            }
            // `e @ (...)` — проверить, что ошибка одна из перечисленных, и назвать её `e`.
            Err(e @ (AppError::AccountNotFound | AppError::SummonerNotFound(_) | AppError::BadRequest)) => {
                return Err(e);
            }
            // Нет клиента и ключа, нет сети, лимит — аккаунт всё равно сохраняем, обновим позже.
            Err(e) => (None, Some(e)),
        };

        // Аккаунт уже был в клиенте, пока его не было в списке, — сессия продолжится.
        let seen = match &snapshot {
            Some(s) if s.source == DataSource::Lcu => {
                let guests = self.guests.lock().unwrap_or_else(PoisonError::into_inner);
                guests.get(&s.puuid).map(|g| g.history.clone()).unwrap_or_default()
            }
            _ => Vec::new(),
        };

        // 2. Сохраняем. Все шаги под одним замком: никто не вклинится между ними.
        let account = self
            .with_storage(move |s| {
                let account = s.add_account(&input, credentials)?;
                if let Some(snapshot) = snapshot {
                    // До снимка: он допишет точку, только если ранг с тех пор изменился.
                    if let Err(e) = s.add_history(account.id, &seen) {
                        let _ = s.delete_account(account.id);
                        return Err(e);
                    }
                    // Например, этот же аккаунт уже есть под старым Riot ID (тот же PUUID).
                    // Тогда откатываем добавление вместе с логином и паролем.
                    if let Err(e) = s.save_snapshot(account.id, &snapshot) {
                        let _ = s.delete_account(account.id);
                        return Err(e);
                    }
                }
                s.get_account(account.id)
            })
            .await?;
        Ok((account, fetch_error))
    }

    async fn update_account(
        &self,
        id: AccountId,
        input: AccountInput,
        login: SecretChange,
        password: SecretChange,
        ban: BanChange,
    ) {
        let result: AppResult<(Account, bool)> = async {
            let before = self.with_storage(move |s| s.get_account(id)).await?;
            let renamed = !same_riot_id(&before.riot_id, &input.riot_id) || before.region != input.region;
            // Есть что терять — сначала убеждаемся, что это тот же игрок с новым ником.
            let has_history = !before.history.is_empty() || before.archived_games > 0;
            let same_player = renamed && has_history;
            if same_player {
                self.check_same_player(&before, &input).await?;
            }
            let account = self
                .with_storage(move |s| {
                    let account = s.update_account(id, &input, login, password, same_player)?;
                    let BanChange::Set(ban) = ban else {
                        return Ok(account);
                    };
                    s.set_ban(id, ban.as_ref())?;
                    s.get_account(id)
                })
                .await?;
            Ok((account, renamed))
        }
        .await;
        match result {
            Ok((account, renamed)) => {
                // Сменили Riot ID или регион — загружаем свежие данные.
                let needs_refresh = renamed || account.cache.is_none();
                self.events.send(Event::AccountEdited(account));
                if needs_refresh {
                    self.refresh(vec![id]).await;
                }
            }
            Err(error) => self.events.send(Event::EditFailed { id, error }),
        }
    }

    /// Новый Riot ID из формы — у того же игрока? По PUUID записи узнаём его нынешний ник
    /// (у клиента League или Riot API) и сравниваем с введённым. Ошибка — это другой игрок
    /// или проверить нечем.
    async fn check_same_player(&self, account: &Account, input: &AccountInput) -> AppResult<()> {
        let mut known = Vec::new();
        if let Some(puuid) = &account.lcu_puuid
            && self.lcu.region().await.is_ok_and(|region| region == input.region)
            && let Ok(summoner) = self.lcu.summoner_by_puuid(puuid).await
            && let Some(current) = lobby::riot_id(&summoner.game_name, &summoner.tag_line)
        {
            known.push(current);
            if rename_verdict(&input.riot_id, &known).is_ok() {
                return Ok(());
            }
        }
        // Клиент мог запомнить старый ник, поэтому спрашиваем и Riot API (если есть ключ).
        // PUUID от прежнего ключа не подойдёт — тогда проверить нечем.
        if let Some(puuid) = &account.puuid
            && self.riot.has_api_key()
            && let Ok(found) = self.riot.account_by_puuid(puuid, input.region).await
            && let (Some(game_name), Some(tag_line)) = (found.game_name, found.tag_line)
        {
            known.push(RiotId { game_name, tag_line });
        }
        rename_verdict(&input.riot_id, &known)
    }

    async fn delete_account(&self, id: AccountId) {
        // Его история игр больше не нужна: останавливаем загрузку, пока есть куда записывать.
        self.stop_history(id);
        let deleted = self
            .with_storage(move |s| {
                let account = s.get_account(id)?;
                s.delete_account(id)?;
                Ok(account)
            })
            .await;
        match deleted {
            Ok(account) => {
                info!(id, "аккаунт удалён");
                if let Some(puuid) = &account.lcu_puuid {
                    self.guests.lock().unwrap_or_else(PoisonError::into_inner).forget(puuid);
                }
                self.events.send(Event::AccountDeleted(id));
                // Удалили аккаунт, который открыт в клиенте, — дальше он «не из списка».
                tokio::spawn(self.clone().meet_guest());
            }
            Err(error) => self.events.send(Event::DeleteFailed { id, error }),
        }
    }

    // ----- Обновление из Riot API -------------------------------------------

    async fn refresh_all(&self) {
        // Ни клиента, ни ключа — каждый аккаунт вернул бы одну и ту же ошибку.
        if !self.riot.has_api_key() && self.lcu.region().await.is_err() {
            self.events.send(Event::Warning(AppError::NoDataSource));
            self.events.send(Event::RefreshAllDone { ok: 0, failed: 0 });
            return;
        }
        let ids = match self.with_storage(|s| s.list_accounts()).await {
            Ok(accounts) => accounts.iter().map(|a| a.id).collect(),
            Err(e) => {
                self.events.send(Event::Warning(e));
                self.events.send(Event::RefreshAllDone { ok: 0, failed: 0 });
                return;
            }
        };
        let (ok, failed) = self.refresh(ids).await;
        info!(ok, failed, "обновление всех аккаунтов завершено");
        self.events.send(Event::RefreshAllDone { ok, failed });
    }

    /// Обновляет аккаунты. Возвращает (успешно, с ошибкой).
    async fn refresh(&self, ids: Vec<AccountId>) -> (usize, usize) {
        // Если API-ключ оказался неверным, остальные запросы к Riot API не отправляем:
        // каждый вернул бы ту же ошибку (а через клиент League обновление продолжится).
        // OnceLock — ячейка, в которую можно записать только один раз.
        let api_failed: Arc<OnceLock<AppError>> = Arc::default();
        let mut tasks = JoinSet::new();

        for id in ids {
            // let-else: аккаунт уже обновляется — guard не выдадут, пропускаем.
            let Some(guard) = RefreshGuard::acquire(&self.refreshing, id) else {
                continue;
            };
            self.events.send(Event::RefreshQueued(id));

            let worker = self.clone();
            let api_failed = Arc::clone(&api_failed);
            tasks.spawn(async move {
                let _guard = guard; // снимет отметку «обновляется», когда задача закончится
                // Ждём свободный пропуск. Семафор никогда не закрывается, поэтому Ok всегда.
                let _slot = worker.refresh_slots.acquire().await.ok();
                match worker.refresh_one(id, api_failed.get()).await {
                    Ok((account, source)) => {
                        worker.events.send(Event::AccountRefreshed { account, source });
                        true
                    }
                    Err(error) => {
                        if error == AppError::InvalidApiKey {
                            let _ = api_failed.set(error.clone());
                        }
                        warn!(id, error = %error, "не удалось обновить аккаунт");
                        worker.events.send(Event::RefreshFailed { id, error });
                        false
                    }
                }
            });
        }

        // join_next() отдаёт задачи по мере завершения.
        let (mut ok, mut failed) = (0, 0);
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(true) => ok += 1,
                _ => failed += 1,
            }
        }
        (ok, failed)
    }

    /// Один аккаунт: запросы к клиенту League или Riot API и запись в кэш.
    /// Возвращает обновлённый аккаунт и источник данных.
    async fn refresh_one(
        &self,
        id: AccountId,
        api_failed: Option<&AppError>,
    ) -> AppResult<(Account, DataSource)> {
        let before = self.with_storage(move |s| s.get_account(id)).await?;
        // Игры, которые уже есть в архиве, через Riot API заново не загружаем.
        let known = self
            .with_storage(move |s| s.archived_matches(id, Some(KNOWN_MATCHES)))
            .await
            .unwrap_or_default();
        let target = Target {
            riot_id: &before.riot_id,
            region: before.region,
            puuid: before.puuid.as_deref(),
            lcu_puuid: before.lcu_puuid.as_deref(),
            known_matches: &known,
            old_level: level_before_break(&before, unix_now()),
        };
        let mut snapshot = self.fetch_snapshot(&target, api_failed).await?;
        self.name_champions(&mut snapshot).await;
        let source = snapshot.source;

        let account = self
            .with_storage(move |s| {
                // Пока шли запросы, аккаунт могли изменить. Если сменились Riot ID или регион,
                // ответ уже про другой аккаунт — не сохраняем его поверх правки.
                let current = s.get_account(id)?;
                if current.riot_id != before.riot_id || current.region != before.region {
                    return Ok(current);
                }
                s.save_snapshot(id, &snapshot)?;
                s.get_account(id)
            })
            .await?;
        // Клиент League отдаёт обе команды отдельным запросом на игру — догружаем их
        // в архив в фоне, чтобы не задерживать обновление (запросы локальные, быстрые).
        if source == DataSource::Lcu {
            tokio::spawn(self.clone().archive_details(id));
        }
        Ok((account, source))
    }

    /// Подробности (обе команды) игр архива, у которых их ещё нет, — из клиента League.
    /// Не больше [`DETAILS_PER_REFRESH`] за раз: остальные — при следующих обновлениях.
    async fn archive_details(self, id: AccountId) {
        let Ok(account) = self.with_storage(move |s| s.get_account(id)).await else {
            return;
        };
        let Ok(missing) = self.with_storage(move |s| s.matches_without_details(id, DETAILS_PER_REFRESH)).await else {
            return;
        };
        let mut saved = 0;
        for match_id in missing {
            match self.match_via_lcu(&account, &match_id).await {
                Ok(mut details) => {
                    self.fill_champion_names(details.players_mut().map(|p| &mut p.stats)).await;
                    if self.with_storage(move |s| s.save_details(id, &details)).await.is_ok() {
                        saved += 1;
                    }
                }
                // Клиент закрыли или сменили сервер — продолжим в другой раз.
                Err(AppError::LcuNotRunning | AppError::WrongClientRegion { .. }) => break,
                Err(e) => debug!(%match_id, error = %e, "подробности игры для архива не загрузились"),
            }
        }
        if saved > 0 {
            debug!(id, saved, "подробности игр сохранены в архив");
            // В них — игроки обеих команд: кто-то из лобби теперь «уже встречался».
            self.lobby.expire_meetings();
        }
    }

    // ----- Загрузка всей истории игр ----------------------------------------

    /// Вся история игр аккаунта — в архив, через Riot API. Обычное обновление берёт только
    /// последние 20 игр; здесь листаем match-v5 назад по 100 номеров, пока Riot их отдаёт,
    /// и сохраняем каждую игру сразу с обеими командами. Игры, у которых подробности уже
    /// есть, пропускаем — поэтому прерванная загрузка продолжается с того же места.
    /// Каждая игра — запрос, лимит ключа разработчика — 100 за 2 минуты: сотня игр
    /// загружается минуты за три (лимиты общие с обычными обновлениями).
    async fn load_history(&self, id: AccountId) {
        if !self.loading_history.lock().unwrap_or_else(PoisonError::into_inner).insert(id) {
            return; // уже загружается
        }
        let mut progress = HistoryProgress::default();
        let mut error = self.history_pages(id, &mut progress).await.err();
        // Убрали из списка раньше нас — значит, нажали «стоп» или удалили аккаунт. Последняя
        // игра тогда могла и не записаться, но это уже не ошибка.
        progress.stopped = !self.stop_history(id);
        if progress.stopped {
            error = None;
        }
        match &error {
            Some(e) => warn!(id, error = %e, saved = progress.saved, "загрузка истории прервалась"),
            None => info!(id, scanned = progress.scanned, saved = progress.saved, "история игр загружена"),
        }
        self.events.send(Event::HistoryDone { account: id, progress, error });
    }

    /// Прекратить загрузку истории аккаунта. `false` — она и не идёт.
    fn stop_history(&self, id: AccountId) -> bool {
        self.loading_history.lock().unwrap_or_else(PoisonError::into_inner).remove(&id)
    }

    fn history_stopped(&self, id: AccountId) -> bool {
        !self.loading_history.lock().unwrap_or_else(PoisonError::into_inner).contains(&id)
    }

    async fn history_pages(&self, id: AccountId, progress: &mut HistoryProgress) -> AppResult<()> {
        if !self.riot.has_api_key() {
            return Err(AppError::MissingApiKey);
        }
        let account = self.with_storage(move |s| s.get_account(id)).await?;
        let region = account.region;
        let by_riot_id = async || self.riot.account_by_riot_id(&account.riot_id, region).await.map(|a| a.puuid);
        let mut puuid = match &account.puuid {
            Some(puuid) => puuid.clone(),
            None => by_riot_id().await?,
        };
        let done = self.with_storage(move |s| s.matches_with_details(id)).await?;
        let mut retried = false;
        let mut start = 0;
        loop {
            if self.history_stopped(id) {
                return Ok(());
            }
            let ids = match self.riot.match_ids(&puuid, region, start).await {
                // PUUID «чужой» (ключ сменили) — найдём аккаунт заново по Riot ID.
                Err(AppError::BadRequest | AppError::AccountNotFound) if !retried => {
                    retried = true;
                    puuid = by_riot_id().await?;
                    continue;
                }
                other => other?,
            };
            let page = ids.len();
            for match_id in ids {
                progress.scanned += 1;
                if done.contains(&match_id) {
                    continue;
                }
                if self.history_stopped(id) {
                    return Ok(());
                }
                let game = match self.riot.match_by_id(&match_id, region).await {
                    Ok(game) => game,
                    // Riot не отдаёт эту игру (служебная или слишком старая) — дальше.
                    Err(AppError::MatchNotFound) => continue,
                    Err(e) => return Err(e),
                };
                let Some(mut summary) = game.summary_for(&puuid) else {
                    continue;
                };
                let mut details = game.details(Some(&puuid));
                self.fill_champion_names(std::iter::once(&mut summary.me)).await;
                self.fill_champion_names(details.players_mut().map(|p| &mut p.stats)).await;
                self.with_storage(move |s| s.archive_game(id, &summary, &details)).await?;
                progress.saved += 1;
                self.events.send(Event::HistoryProgress { account: id, progress: *progress });
            }
            self.events.send(Event::HistoryProgress { account: id, progress: *progress });
            if page < HISTORY_PAGE {
                return Ok(()); // дошли до конца истории
            }
            start += HISTORY_PAGE;
        }
    }

    /// Получить данные аккаунта из лучшего доступного источника:
    /// 1. клиент League — если он запущен на том же сервере, что и аккаунт;
    /// 2. иначе Riot API — если задан ключ;
    /// 3. иначе — понятная ошибка: что запустить или что настроить.
    async fn fetch_snapshot(
        &self,
        target: &Target<'_>,
        api_failed: Option<&AppError>,
    ) -> AppResult<AccountSnapshot> {
        let lcu_error = match self.lcu.region().await {
            Ok(client_region) if client_region == target.region => {
                match self.fetch_via_lcu(target).await {
                    Ok(snapshot) => return Ok(snapshot),
                    // Клиент ответил «нет такого игрока» — Riot API скажет то же самое.
                    Err(e @ AppError::AccountNotFound) => return Err(e),
                    // Клиент закрылся посреди запроса и т.п. — попробуем Riot API.
                    Err(e) => e,
                }
            }
            Ok(client_region) => AppError::WrongClientRegion {
                client: client_region.label(),
                account: target.region.label(),
            },
            Err(e) => e,
        };

        if !self.riot.has_api_key() {
            // Клиент просто не запущен — подсказываем оба варианта.
            return Err(match lcu_error {
                AppError::LcuNotRunning => AppError::NoDataSource,
                other => other,
            });
        }
        if let Some(error) = api_failed {
            return Err(error.clone());
        }
        debug!(region = %target.region, reason = %lcu_error, "клиент League не подходит, идём в Riot API");
        self.fetch_via_api(target).await
    }

    async fn fetch_via_lcu(&self, target: &Target<'_>) -> AppResult<AccountSnapshot> {
        let mut snapshot = self.lcu_snapshot(target).await?;
        // Клиент не показывает поражения аккаунтов, в которые в нём не выполнен вход.
        // С API-ключом берём настоящие победы и поражения из Riot API (1–2 запроса);
        // не получилось — остаёмся с данными клиента (поражения «скрыты»).
        if snapshot.ranked.has_hidden_losses() && self.riot.has_api_key() {
            match self.api_ranked(target).await {
                Ok(ranked) => snapshot.ranked = ranked,
                Err(e) => debug!(error = %e, "поражения из Riot API не загрузились"),
            }
        }
        // Позиции, которые мы запомнили во время игры: в истории клиент их часто не отдаёт или
        // путает. Где роли раздаёт сам подбор, верим истории — там они взяты по месту в команде.
        let positions = self.positions.lock().unwrap_or_else(PoisonError::into_inner);
        let games = snapshot.matches.iter_mut().flatten();
        for game in games.filter(|g| g.me.position.is_empty() || !has_assigned_roles(g.queue_id)) {
            if let Some(position) = MatchSummary::game_id(&game.id).and_then(|id| positions.get(&id)) {
                game.me.position.clone_from(position);
            }
        }
        drop(positions);
        Ok(snapshot)
    }

    async fn lcu_snapshot(&self, target: &Target<'_>) -> AppResult<AccountSnapshot> {
        if let Some(puuid) = target.lcu_puuid {
            // По PUUID находим игрока, даже если он сменил Riot ID.
            match self.lcu.fetch_by_puuid(puuid, target.riot_id, target.region, target.old_level).await {
                Err(AppError::AccountNotFound) => {} // ниже попробуем по Riot ID
                other => return other,
            }
        }
        self.lcu.fetch_by_riot_id(target.riot_id, target.region, target.old_level).await
    }

    /// Только ранги — через Riot API (PUUID API известен — 1 запрос, иначе 2).
    async fn api_ranked(&self, target: &Target<'_>) -> AppResult<RankedQueues> {
        if let Some(puuid) = target.puuid {
            match self.riot.ranked_by_puuid(puuid, target.region).await {
                // PUUID «чужой» (сменили ключ) — найдём заново по Riot ID.
                Err(AppError::BadRequest | AppError::AccountNotFound) => {}
                other => return other,
            }
        }
        let account = self.riot.account_by_riot_id(target.riot_id, target.region).await?;
        self.riot.ranked_by_puuid(&account.puuid, target.region).await
    }

    async fn fetch_via_api(&self, target: &Target<'_>) -> AppResult<AccountSnapshot> {
        if let Some(puuid) = target.puuid {
            match self
                .riot
                .fetch_by_puuid(puuid, target.riot_id, target.region, target.known_matches)
                .await
            {
                // PUUID Riot API зашифрован под конкретный проект. Если сменить ключ
                // разработчика на Personal API Key, старый PUUID станет «чужим»
                // и Riot ответит 400. Тогда ищем аккаунт заново по Riot ID.
                Err(AppError::BadRequest | AppError::AccountNotFound) => {}
                other => return other,
            }
        }
        self.riot.fetch_by_riot_id(target.riot_id, target.region).await
    }

    /// Русские названия чемпионов. Не получилось с CommunityDragon — берём из клиента League
    /// (на его языке).
    async fn champion_names(&self) -> AppResult<Arc<HashMap<i32, String>>> {
        match self.images.champion_names().await {
            Ok(names) => Ok(names),
            Err(e) => match self.lcu.champion_names().await {
                Ok(names) if !names.is_empty() => Ok(Arc::new(names)),
                _ => Err(e),
            },
        }
    }

    /// То же для лобби и Clash: там важна каждая секунда, и сайт с названиями долго не ждём.
    /// Пусто — пока не узнали.
    async fn champion_names_soon(&self) -> HashMap<i32, String> {
        // Отдельной задачей: не дождались — загрузка всё равно дойдёт до конца, а не начнётся
        // заново при следующем опросе.
        let images = self.images.clone();
        let loading = tokio::spawn(async move { images.champion_names().await });
        match tokio::time::timeout(CHAMPION_NAMES_WAIT, loading).await {
            Ok(Ok(Ok(names))) => HashMap::clone(&names),
            _ => self.lcu.champion_names().await.unwrap_or_default(),
        }
    }

    /// Русские названия чемпионов в загруженных играх: и у самого аккаунта, и у всех игроков,
    /// если игры пришли с подробностями. Негде узнать — названия останутся пустыми, на строке
    /// будет «чемпион #id».
    async fn name_champions(&self, snapshot: &mut AccountSnapshot) {
        // Ссылки собираем заранее: задаче, которая ждёт сеть, перебор с замыканиями не передать.
        let mut players: Vec<&mut PlayerStats> = Vec::new();
        for game in snapshot.matches.iter_mut().flatten() {
            players.push(&mut game.me);
        }
        for details in &mut snapshot.details {
            players.extend(details.players_mut().map(|p| &mut p.stats));
        }
        self.fill_champion_names(players.into_iter()).await;
    }

    /// Подставляет названия чемпионов туда, где их ещё нет. `true` — что-то подставили.
    /// `impl Iterator<Item = &mut PlayerStats>` — любой перебор изменяемых ссылок:
    /// и игры одного аккаунта, и десять игроков из подробностей игры.
    async fn fill_champion_names<'a>(&self, players: impl Iterator<Item = &'a mut PlayerStats>) -> bool {
        let missing: Vec<&mut PlayerStats> = players.filter(|p| p.champion.is_empty()).collect();
        if missing.is_empty() {
            return false;
        }
        let names = match self.champion_names().await {
            Ok(names) => names,
            Err(e) => {
                debug!(error = %e, "названия чемпионов не загрузились");
                return false;
            }
        };
        let mut named = false;
        for player in missing {
            named |= player.name_champion(&names);
        }
        named
    }

    /// Один раз правит игры, сохранённые прежними версиями: роли (клиент League часто угадывал
    /// их неверно) и пустые названия чемпионов. Сами игры заново не загружает.
    async fn repair_archive(self) {
        let waiting = self
            .with_storage(|s| {
                if s.setting(ARCHIVE_REPAIRED_SETTING)?.is_some() {
                    return Ok(false);
                }
                let has_games = s.list_accounts()?.iter().any(|a| a.archived_games > 0);
                if !has_games {
                    s.set_setting(ARCHIVE_REPAIRED_SETTING, "1")?; // чинить нечего
                }
                Ok(has_games)
            })
            .await;
        if waiting != Ok(true) {
            return;
        }
        // Названий нет (ни сети, ни клиента) — роли поправим сейчас, а названия — в другой запуск.
        let names = self.champion_names().await.ok();
        let known = names.is_some();
        let names = names.unwrap_or_default();
        let (mut after, mut fixed) = (0, 0);
        let result = loop {
            let names = Arc::clone(&names);
            match self.with_storage(move |s| s.repair_games(after, REPAIR_BATCH, &names)).await {
                Ok((Some(last), count)) => {
                    after = last;
                    fixed += count;
                }
                Ok((None, _)) => {
                    break self
                        .with_storage(move |s| {
                            s.repair_cached_games()?;
                            if known {
                                s.set_setting(ARCHIVE_REPAIRED_SETTING, "1")?;
                            }
                            Ok(())
                        })
                        .await;
                }
                Err(e) => break Err(e),
            }
            tokio::time::sleep(REPAIR_PAUSE).await;
        };
        match result {
            Ok(()) => info!(fixed, "игры, сохранённые прежними версиями, поправлены"),
            Err(e) => warn!(error = %e, fixed, "игры, сохранённые прежними версиями, поправлены не все"),
        }
        if fixed > 0 {
            self.reload_accounts().await;
        }
    }

    // ----- Подробности игры -------------------------------------------------

    /// Обе команды одной игры: из архива, если она там уже есть; иначе из клиента League
    /// (если он на сервере этой игры) или через Riot API — и в архив.
    ///
    /// В старых записях кое-чего не хватает (см. [`MatchDetails::is_outdated`]): их показываем
    /// сразу, а полные подробности берём заново. Не вышло — остаётся запись.
    async fn load_match(&self, account_id: AccountId, match_id: &str) -> AppResult<MatchDetails> {
        let key = match_id.to_string();
        let archived = self.with_storage(move |s| s.archived_details(account_id, &key)).await.ok().flatten();
        let Some(mut old) = archived else {
            let details = self.fetch_match(account_id, match_id).await?;
            self.save_match(account_id, &details).await;
            return Ok(details);
        };
        // Названия чемпионов могли не загрузиться, когда игру сохраняли.
        if self.fill_champion_names(old.players_mut().map(|p| &mut p.stats)).await {
            self.save_match(account_id, &old).await;
        }
        if !old.is_outdated() {
            return Ok(old);
        }
        self.events.send(Event::MatchLoaded { match_id: match_id.to_string(), result: Ok(old.clone()) });
        match self.fetch_match(account_id, match_id).await {
            Ok(fresh) if fresh.is_better_than(&old) => {
                self.save_match(account_id, &fresh).await;
                Ok(fresh)
            }
            _ => Ok(old),
        }
    }

    /// Подробности из клиента League, а если он не запущен или на другом сервере, — через Riot API.
    async fn fetch_match(&self, account_id: AccountId, match_id: &str) -> AppResult<MatchDetails> {
        let account = self.with_storage(move |s| s.get_account(account_id)).await?;
        let mut details = match self.match_via_lcu(&account, match_id).await {
            Ok(details) => details,
            Err(lcu_error) => {
                if !self.riot.has_api_key() {
                    // Клиент просто не запущен — подсказываем оба варианта.
                    return Err(match lcu_error {
                        AppError::LcuNotRunning | AppError::WrongClientRegion { .. } => AppError::NoDataSource,
                        other => other,
                    });
                }
                debug!(reason = %lcu_error, "подробности игры — через Riot API");
                let game = self.riot.match_by_id(match_id, account.region).await?;
                game.details(account.puuid.as_deref())
            }
        };
        details.mark_me(&account.riot_id);
        self.fill_champion_names(details.players_mut().map(|p| &mut p.stats)).await;
        Ok(details)
    }

    /// Подробности — в архив. Не сохранились — не страшно: окно всё равно их покажет.
    async fn save_match(&self, account_id: AccountId, details: &MatchDetails) {
        let saved = details.clone();
        if let Err(e) = self.with_storage(move |s| s.save_details(account_id, &saved)).await {
            debug!(error = %e, "подробности игры не сохранились в архив");
        }
    }

    /// Нынешние ранги игроков (для окна «Подробности игры»). Клиент League отдаёт ранги
    /// только игроков своего сервера; для остальных нужен API-ключ. Кого найти не
    /// удалось (сменил ник, скрыт) — того просто нет в ответе.
    async fn player_ranks(
        &self,
        account_id: AccountId,
        players: Vec<RiotId>,
    ) -> AppResult<Vec<(RiotId, RankedQueues)>> {
        let region = self.with_storage(move |s| s.get_account(account_id)).await?.region;
        let via_lcu = self.lcu.region().await.is_ok_and(|client| client == region);
        let via_api = self.riot.has_api_key();
        if !via_lcu && !via_api {
            return Err(AppError::NoDataSource);
        }
        // JoinSet — набор задач, которые идут одновременно; ниже ждём их все.
        let mut tasks = JoinSet::new();
        for id in players {
            let worker = self.clone();
            tasks.spawn(async move {
                let mut ranked = Err(AppError::NoDataSource);
                if via_lcu {
                    ranked = async {
                        let summoner = worker.lcu.summoner_by_riot_id(&id).await?;
                        worker.lcu.ranked_by_puuid(&summoner.puuid).await
                    }
                    .await;
                }
                if ranked.is_err() && via_api {
                    ranked = async {
                        let account = worker.riot.account_by_riot_id(&id, region).await?;
                        worker.riot.ranked_by_puuid(&account.puuid, region).await
                    }
                    .await;
                }
                (id, ranked)
            });
        }
        let mut found = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            if let Ok((id, Ok(ranked))) = joined {
                found.push((id, ranked));
            }
        }
        Ok(found)
    }

    async fn match_via_lcu(&self, account: &Account, match_id: &str) -> AppResult<MatchDetails> {
        let client_region = self.lcu.region().await?;
        if client_region != account.region {
            return Err(AppError::WrongClientRegion {
                client: client_region.label(),
                account: account.region.label(),
            });
        }
        let game_id = MatchSummary::game_id(match_id).ok_or(AppError::MatchNotFound)?;
        let game = self.lcu.match_details(game_id).await?;
        Ok(game.details(account.lcu_puuid.as_deref()))
    }

    // ----- Буфер обмена -----------------------------------------------------

    /// Логин/пароль идут из хранилища паролей прямо в буфер обмена, минуя окно.
    async fn copy_credential(&self, id: AccountId, kind: CredentialKind) {
        if let Some(generation) = self.copy_and_notify(id, kind).await {
            self.clear_clipboard_later(generation).await;
        }
    }

    /// Кнопка «Войти»: логин в буфер, затем запуск Riot Client.
    /// В сам клиент ничего не вводится — пользователь вставляет логин и пароль сам.
    async fn start_login(&self, id: AccountId) {
        let Some(generation) = self.copy_and_notify(id, CredentialKind::Login).await else {
            return; // логина нет — клиент запускать незачем, ошибка уже в окне
        };
        match blocking(launcher::launch_riot_client).await {
            Ok(true) => self.events.send(Event::RiotClientLaunched),
            Ok(false) => {} // не Windows: логин скопирован, клиент пользователь откроет сам
            Err(e) => self.events.send(Event::Warning(e)),
        }
        self.clear_clipboard_later(generation).await;
    }

    /// Копирует и сообщает окну. `None` — не получилось (окно уже получило `CopyFailed`).
    async fn copy_and_notify(&self, id: AccountId, kind: CredentialKind) -> Option<u64> {
        match self.try_copy(id, kind).await {
            Ok(generation) => {
                self.events.send(Event::CredentialCopied {
                    kind,
                    clear_after_secs: self.clipboard_clear_after.as_secs(),
                });
                Some(generation)
            }
            Err(e) => {
                self.events.send(Event::CopyFailed(e));
                None
            }
        }
    }

    /// Ждёт и стирает буфер, если там всё ещё наш секрет.
    async fn clear_clipboard_later(&self, generation: u64) {
        // sleep в tokio не занимает поток: задача просто «спит».
        tokio::time::sleep(self.clipboard_clear_after).await;
        for _ in 0..CLIPBOARD_CLEAR_ATTEMPTS {
            let clipboard = self.clipboard.clone();
            match blocking(move || Ok(clipboard.clear_if_ours(Some(generation)))).await {
                Ok(Clearing::Cleared) => {
                    self.events.send(Event::ClipboardCleared);
                    return;
                }
                // Буфер занят другой программой — секрет ещё там, пробуем снова.
                Ok(Clearing::Busy) => tokio::time::sleep(CLIPBOARD_RETRY).await,
                Ok(Clearing::NotOurs) | Err(_) => return,
            }
        }
    }

    async fn try_copy(&self, id: AccountId, kind: CredentialKind) -> AppResult<u64> {
        if kind == CredentialKind::Password {
            self.confirm_user("LoL Account Manager: скопировать пароль").await?;
        }
        let mut credentials = self.with_storage(move |s| s.credentials(id)).await?;
        // Забираем нужное поле (take), второе затрётся в памяти вместе с credentials.
        let secret = match kind {
            CredentialKind::Login => credentials.login.take(),
            CredentialKind::Password => credentials.password.take(),
        }
        .ok_or(AppError::CredentialMissing(kind.label()))?;
        let clipboard = self.clipboard.clone();
        blocking(move || clipboard.copy_secret(secret)).await
    }

    // ----- Папка игры -------------------------------------------------------

    /// Сохранить папку игры (`None` — искать автоматически) и сразу искать клиент там.
    async fn set_league_dir(&self, dir: Option<String>) -> AppResult<LeagueDirInfo> {
        // «Копировать как путь» в Проводнике добавляет кавычки — убираем их.
        let dir = dir
            .map(|d| d.trim().trim_matches('"').trim().to_string())
            .filter(|d| !d.is_empty());
        let (info, dirs) = self
            .with_storage(move |s| {
                match &dir {
                    Some(path) => {
                        if !Path::new(path).is_dir() {
                            return Err(AppError::LeagueDirNotFound(path.clone()));
                        }
                        if !lockfile::is_install_dir(Path::new(path)) {
                            return Err(AppError::LeagueDirInvalid);
                        }
                        s.set_setting(LEAGUE_DIR_SETTING, path)?;
                    }
                    None => s.delete_setting(LEAGUE_DIR_SETTING)?,
                }
                Ok(league_dirs(dir))
            })
            .await?;
        // Новые папки сразу видит и наблюдатель за клиентом: у клонов LcuClient общий список.
        self.lcu.set_dirs(dirs);
        info!(custom = ?info.custom, found = ?info.found, "папка игры");
        Ok(info)
    }

    // ----- API-ключ ---------------------------------------------------------

    /// Проверить введённый ключ (`Some`) или сохранённый (`None`).
    async fn check_api_key(&self, candidate: Option<Secret>) -> AppResult<()> {
        let client = match candidate {
            // Введённый ключ проверяем отдельным клиентом: сохранённый не меняется.
            Some(raw) => self.riot.clone().with_api_key(ApiKey::new(raw.expose())?),
            None => self.riot.clone(),
        };
        client.check_api_key(KEY_CHECK_REGION).await
    }

    async fn save_api_key(&self, raw: Secret) -> AppResult<()> {
        let key = ApiKey::new(raw.expose())?;
        // Сначала проверяем в Riot: нерабочий ключ сохранять незачем.
        self.riot
            .clone()
            .with_api_key(key.clone())
            .check_api_key(KEY_CHECK_REGION)
            .await?;
        self.with_storage(move |s| s.set_api_key(raw.expose())).await?;
        self.riot.set_api_key(Some(key));
        // С прежним ключом поражения игроков лобби могли не загрузиться — пробуем снова.
        self.lobby.expire();
        info!("API-ключ сохранён");
        Ok(())
    }

    async fn delete_api_key(&self) -> AppResult<()> {
        self.with_storage(|s| s.delete_api_key()).await?;
        self.riot.set_api_key(None);
        info!("API-ключ удалён");
        Ok(())
    }
}

/// Можно ли считать `new` новым ником того же игрока. `known` — его нынешний ник по данным
/// клиента League и Riot API (что удалось узнать): хватает одного совпадения.
fn rename_verdict(new: &RiotId, known: &[RiotId]) -> AppResult<()> {
    if known.is_empty() {
        Err(AppError::RenameUnverified)
    } else if known.iter().any(|id| same_riot_id(id, new)) {
        Ok(())
    } else {
        Err(AppError::OtherPlayer)
    }
}

/// Аккаунт из файла — в список, вместе с баном, если тот ещё действует.
fn add_imported(
    storage: &mut Storage,
    input: &AccountInput,
    credentials: Credentials,
    ban: Option<Ban>,
) -> AppResult<AccountId> {
    let id = storage.add_account(input, credentials)?.id;
    if let Some(ban) = ban.filter(|ban| ban.is_active(unix_now())) {
        storage.set_ban(id, Some(&ban))?;
    }
    Ok(id)
}

/// Записать файл целиком или не трогать прежний: пишем рядом во временный файл и
/// переименовываем его поверх. Сбой посреди записи не испортит старую копию.
async fn write_replacing(path: &Path, data: &[u8]) -> AppResult<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let tmp = path.with_file_name(name);
    let written = async {
        let mut file = tokio::fs::File::create(&tmp).await?;
        file.write_all(data).await?;
        file.sync_all().await?; // дождаться, пока данные окажутся на диске
        drop(file);
        tokio::fs::rename(&tmp, path).await
    }
    .await;
    if written.is_err() {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
    Ok(written?)
}

/// Что `watch_clash` помнит между опросами (сбрасывается при смене турнира).
#[derive(Default)]
struct ClashCache {
    tournament_id: i64,
    my_puuid: Option<String>,
    champions: HashMap<i32, String>,
    /// id чемпиона → его основные линии.
    positions: HashMap<i32, Vec<lobby::Position>>,
    /// id чемпиона → его основная линия (`None` — клиент не знает).
    main_positions: HashMap<i32, Option<lobby::Position>>,
    /// summonerId → игрок с Riot ID, рангами и разведкой.
    players: HashMap<u64, ClashPlayer>,
    /// У кого разведка уже загружена (даже если пустая).
    scouted: HashSet<u64>,
    /// Турниры, в которых у аккаунта из клиента есть команда.
    registered: Vec<i64>,
}

/// Показать ли «обновлено до …» над списком: эту версию ещё не видели. Новая установка
/// (настройки нет и аккаунтов нет) — не обновление: запоминаем версию и молчим.
/// Настройки нет, а аккаунты есть — обновились с версии, где её ещё не было.
fn whats_new_pending(storage: &mut Storage) -> AppResult<bool> {
    let current = Version::current().to_string();
    match storage.setting(WHATS_NEW_SETTING)? {
        Some(seen) => Ok(seen != current),
        None if storage.list_accounts()?.is_empty() => {
            storage.set_setting(WHATS_NEW_SETTING, &current)?;
            Ok(false)
        }
        None => Ok(true),
    }
}

/// Часы компьютера, мс от 1970 года: по ним клиент League ведёт таймер выбора чемпионов.
fn unix_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |time| time.as_secs_f64() * 1000.0)
}

/// Значение настройки «проверять обновления»: выключает только явный «0».
fn update_check_enabled(setting: Option<String>) -> bool {
    setting.as_deref() != Some("0")
}

/// Где искать клиент League с учётом папки из настроек, и где игра нашлась.
/// Блокирующая функция (проверяет диск).
fn league_dirs(custom: Option<String>) -> (LeagueDirInfo, Vec<PathBuf>) {
    let dirs = lockfile::candidate_dirs(custom.as_deref().map(Path::new));
    let found = lockfile::find_install_dir(&dirs);
    (LeagueDirInfo { custom, found }, dirs)
}

/// Какой аккаунт ищем. Поля — ссылки (`&'a`), а не копии: структура живёт недолго,
/// пока идут запросы, и только читает данные аккаунта. `'a` говорит компилятору:
/// «Target не переживёт данные, на которые ссылается».
struct Target<'a> {
    riot_id: &'a RiotId,
    region: Region,
    /// PUUID Riot API (если уже известен).
    puuid: Option<&'a str>,
    /// PUUID клиента League (если уже известен).
    lcu_puuid: Option<&'a str>,
    /// Последние игры из кэша: через Riot API их заново не загружаем.
    known_matches: &'a [MatchSummary],
    /// Уровень при прошлом обновлении, если оно было давно (см. [`level_before_break`]).
    old_level: Option<i64>,
}

/// Уровень аккаунта при прошлом обновлении, если с тех пор прошло больше [`LONG_BREAK`]. Уровень с
/// тех пор вырос — значит, игр могло набраться больше, чем приходит за обычный запрос.
fn level_before_break(account: &Account, now: i64) -> Option<i64> {
    let cache = account.cache.as_ref().filter(|c| now - c.fetched_at > LONG_BREAK)?;
    Some(cache.summoner_level)
}

/// Клиент уже записал игру: в истории появилась новая, а если она рейтинговая —
/// изменился и ранг её очереди (LP и игра в истории приходят не одновременно).
fn game_recorded(before: &Account, after: &Account) -> bool {
    let newest = |a: &Account| a.cache.as_ref()?.matches.as_ref()?.first().cloned();
    let Some(game) = newest(after) else {
        return false;
    };
    if newest(before).is_some_and(|old| old.id == game.id) {
        return false; // новой игры ещё нет
    }
    match Queue::from_queue_id(game.queue_id) {
        Some(queue) => {
            let stats = |a: &Account| a.cache.as_ref().and_then(|c| queue.stats(&c.ranked).cloned());
            stats(before) != stats(after)
        }
        None => true, // не рейтинговая — ранг и не должен меняться
    }
}

/// Это тот же аккаунт, что сейчас в клиенте League?
/// По PUUID клиента — надёжно, по Riot ID — если PUUID ещё не известен.
pub fn is_same_account(account: &Account, region: Region, riot_id: &RiotId, lcu_puuid: &str) -> bool {
    if account.region != region {
        return false;
    }
    match &account.lcu_puuid {
        Some(known) => known == lcu_puuid,
        None => {
            account.riot_id.game_name.to_lowercase() == riot_id.game_name.to_lowercase()
                && account.riot_id.tag_line.to_lowercase() == riot_id.tag_line.to_lowercase()
        }
    }
}

/// Свой аккаунт из списка, в который вошли. Riot ID один на все серверы, поэтому сервер не нужен.
fn logged_in_account<'a>(accounts: &'a [Account], info: &LoginInfo) -> Option<&'a Account> {
    accounts.iter().filter(|a| !a.friend).find(|a| match &a.lcu_puuid {
        Some(known) => *known == info.puuid,
        None => same_riot_id(&a.riot_id, &info.riot_id),
    })
}

/// Номера (PUUID) аккаунтов в Riot API, с которыми получился опрос «в игре».
type ApiPuuids = HashMap<(RiotId, Region), String>;

/// Кто из аккаунтов сейчас в игре: аккаунт, его номер (PUUID) в Riot API и сама игра.
/// `find` находит номер по Riot ID, `ask` спрашивает игру по номеру. Вторая часть ответа —
/// ошибка, на которой опрос прервался (`None` — спросили обо всех).
///
/// Номера в базе может не быть (аккаунт обновлялся только через клиент League), а прежний —
/// стать «чужим» (сменили ключ). Тогда находим его здесь и запоминаем в `puuids`, пока
/// программа работает: со следующего опроса — снова один запрос на аккаунт.
async fn games_in_progress<'a, Found, Answer>(
    accounts: Vec<&'a Account>,
    puuids: &mut ApiPuuids,
    find: impl Fn(&'a Account) -> Found,
    ask: impl Fn(String, Region) -> Answer,
) -> (Vec<(&'a Account, String, CurrentGameDto)>, Option<AppError>)
where
    Found: Future<Output = AppResult<String>>,
    Answer: Future<Output = AppResult<Option<CurrentGameDto>>>,
{
    let mut live = Vec::new();
    for account in accounts {
        let key = (account.riot_id.clone(), account.region);
        let known = puuids.get(&key).or(account.puuid.as_ref()).cloned();
        let mut answer = match known {
            Some(puuid) => ask(puuid.clone(), account.region).await.map(|game| (puuid, game)),
            None => Err(AppError::AccountNotFound),
        };
        if matches!(answer, Err(AppError::BadRequest | AppError::AccountNotFound)) {
            answer = match find(account).await {
                Ok(puuid) => ask(puuid.clone(), account.region).await.map(|game| (puuid, game)),
                Err(error) => Err(error),
            };
        }
        match answer {
            Ok((puuid, game)) => {
                live.extend(game.map(|game| (account, puuid.clone(), game)));
                puuids.insert(key, puuid);
            }
            // Ник сменился или номер не подошёл — это только про этот аккаунт.
            Err(error @ (AppError::BadRequest | AppError::AccountNotFound)) => {
                debug!(id = account.id, %error, "не удалось узнать, идёт ли игра");
            }
            // Ключ истёк, лимит, нет сети — просто не знаем; попробуем в следующий раз.
            Err(error) => {
                debug!(id = account.id, %error, "не удалось узнать, идёт ли игра");
                return (live, Some(error));
            }
        }
    }
    (live, None)
}

/// Отметка «аккаунт обновляется».
///
/// Пока guard жив, второй для того же аккаунта не выдаётся. Когда guard уничтожается
/// (задача закончилась успешно, с ошибкой или была прервана при выходе), `Drop` сам
/// снимает отметку. Забыть её снять невозможно — это и есть идиома RAII.
struct RefreshGuard {
    set: Arc<Mutex<HashSet<AccountId>>>,
    id: AccountId,
}

impl RefreshGuard {
    fn acquire(set: &Arc<Mutex<HashSet<AccountId>>>, id: AccountId) -> Option<Self> {
        // insert() возвращает false, если такой id уже есть.
        let inserted = set.lock().unwrap_or_else(PoisonError::into_inner).insert(id);
        // bool::then — «если true, то Some(значение), иначе None».
        inserted.then(|| Self {
            set: Arc::clone(set),
            id,
        })
    }
}

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draft::BanMoment;
    use crate::riot::{Division, RankedStats, Tier};
    use crate::storage::CachedProfile;

    #[test]
    fn rename_needs_proof_that_it_is_the_same_player() {
        let id = |s: &str| RiotId::parse(s).unwrap();
        let new = id("Новый#RU1");
        assert_eq!(rename_verdict(&new, &[]), Err(AppError::RenameUnverified));
        assert_eq!(rename_verdict(&new, &[id("Старый#RU1")]), Err(AppError::OtherPlayer));
        assert_eq!(rename_verdict(&new, &[id("новый#ru1")]), Ok(()), "регистр не важен");
        // Клиент помнит старый ник, Riot API уже знает новый.
        assert_eq!(rename_verdict(&new, &[id("Старый#RU1"), id("Новый#RU1")]), Ok(()));
    }

    /// «Отменить» действует до конца выбора чемпионов — или пока автобан не включат заново.
    #[test]
    fn enabling_auto_ban_again_forgets_the_skip() {
        let settings = |enabled, moment| {
            let mut settings = DraftSettings::default();
            settings.ban.enabled = enabled;
            settings.ban.moment = moment;
            settings
        };
        let control = DraftControl::new(settings(true, BanMoment::AfterPause));
        let skipped = || control.skipped.load(Ordering::SeqCst);
        control.skip(true);
        control.set(settings(true, BanMoment::AtEnd));
        assert!(skipped(), "поменяли другое — отмена в силе");
        control.set(settings(false, BanMoment::AtEnd));
        control.set(settings(true, BanMoment::AtOnce));
        assert!(!skipped());
        assert_eq!(control.settings(), settings(true, BanMoment::AtOnce), "действует последняя настройка");
    }

    #[tokio::test]
    async fn export_replaces_the_file_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("lolam-write-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("копия.json");
        write_replacing(&path, b"old, longer").await.unwrap();
        write_replacing(&path, b"new").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // Записать нельзя (вместо файла папка) — ошибка, и временного файла не остаётся.
        let busy = dir.join("папка");
        std::fs::create_dir(&busy).unwrap();
        assert!(write_replacing(&busy, b"x").await.is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Аккаунт с рангом Solo/Duo (LP) и последней игрой (id, очередь).
    fn account_after(lp: i32, game: (&str, i32)) -> Account {
        let summary = MatchSummary {
            id: game.0.into(),
            win: true,
            remake: false,
            queue_id: game.1,
            played_at: 0,
            duration_secs: 1800,
            stats_version: crate::riot::models::MATCH_STATS_VERSION,
            me: PlayerStats::default(),
        };
        Account {
            id: 1,
            riot_id: RiotId::parse("Name#RU1").unwrap(),
            region: Region::Ru,
            puuid: None,
            lcu_puuid: None,
            note: String::new(),
            tags: vec![],
            secret_ref: String::new(),
            has_login: false,
            has_password: false,
            ban: None,
            friend: false,
            created_at: 0,
            cache: Some(CachedProfile {
                profile_icon_id: 1,
                summoner_level: 30,
                ranked: RankedQueues {
                    solo: Some(RankedStats {
                        tier: Tier::Gold,
                        division: Division::Two,
                        lp,
                        wins: 10,
                        losses: Some(10),
                    }),
                    flex: None,
                },
                matches: Some(vec![summary]),
                fetched_at: 0,
            }),
            history: vec![],
            archived_games: 0,
            ranked_games: vec![],
        }
    }

    #[test]
    fn game_is_recorded_when_both_game_and_lp_arrive() {
        let before = account_after(40, ("RU_1", 420));
        // Клиент уже отдал LP, а игру в истории ещё нет — ждём дальше.
        assert!(!game_recorded(&before, &account_after(59, ("RU_1", 420))));
        // Игра есть, но LP ещё старые — тоже ждём.
        assert!(!game_recorded(&before, &account_after(40, ("RU_2", 420))));
        assert!(game_recorded(&before, &account_after(59, ("RU_2", 420))));
        // ARAM: ранг не меняется — хватает самой игры.
        assert!(game_recorded(&before, &account_after(40, ("RU_2", 450))));
    }

    /// Прошлый уровень нужен только после долгого перерыва.
    #[test]
    fn long_history_is_asked_only_after_a_break() {
        let account = account_after(40, ("RU_1", 420)); // обновлён в момент 0
        assert_eq!(level_before_break(&account, LONG_BREAK), None);
        assert_eq!(level_before_break(&account, LONG_BREAK + 1), Some(30));
        let new = Account { cache: None, ..account };
        assert_eq!(level_before_break(&new, LONG_BREAK + 1), None, "ещё не обновлялся");
    }

    /// Опрос «в игре» с выдуманным Riot API: номер (PUUID) игрока — «ник/ключ», номер с другим
    /// ключом — «чужой» (400), ника «Сменил» больше нет, «Дома» не играет, остальные в игре.
    /// Возвращает, кто в игре, сколько ушло запросов и что прервало опрос.
    async fn playing(
        accounts: &[Account],
        puuids: &mut ApiPuuids,
        key: &str,
    ) -> (Vec<AccountId>, u32, Option<AppError>) {
        let requests = std::cell::Cell::new(0);
        let (games, error) = games_in_progress(
            accounts.iter().collect(),
            puuids,
            |account| {
                requests.set(requests.get() + 1);
                std::future::ready(match account.riot_id.game_name.as_str() {
                    "Сменил" => Err(AppError::AccountNotFound),
                    name => Ok(format!("{name}/{key}")),
                })
            },
            |puuid, _| {
                requests.set(requests.get() + 1);
                std::future::ready(match puuid.split_once('/') {
                    _ if key == "истёк" => Err(AppError::InvalidApiKey),
                    Some((_, k)) if k != key => Err(AppError::BadRequest),
                    Some(("Дома", _)) => Ok(None),
                    _ => Ok(Some(CurrentGameDto {
                        game_id: 1,
                        game_start_time: 0,
                        game_queue_config_id: 420,
                        participants: vec![],
                    })),
                })
            },
        )
        .await;
        (games.iter().map(|(account, ..)| account.id).collect(), requests.get(), error)
    }

    /// Аккаунт для опроса «в игре»; `puuid` — номер, сохранённый в базе.
    fn polled(id: AccountId, name: &str, puuid: Option<&str>) -> Account {
        Account {
            id,
            riot_id: RiotId::parse(&format!("{name}#RU1")).unwrap(),
            puuid: puuid.map(str::to_string),
            ..account_after(0, ("RU_1", 420))
        }
    }

    /// Друга обновляли только через клиент League — номера в Riot API у него ещё нет.
    #[tokio::test]
    async fn live_poll_finds_accounts_without_a_saved_puuid() {
        let accounts = [
            polled(1, "Сменил", None),
            polled(2, "Друг", None),
            polled(3, "Дома", None),
            polled(4, "Свой", Some("Свой/ключ")),
        ];
        let mut puuids = ApiPuuids::new();
        // Ненайденный ник не мешает остальным.
        assert_eq!(playing(&accounts, &mut puuids, "ключ").await, (vec![2, 4], 6, None));
        // Номера запомнили: дальше по запросу на аккаунт.
        assert_eq!(playing(&accounts, &mut puuids, "ключ").await, (vec![2, 4], 4, None));
    }

    #[tokio::test]
    async fn live_poll_survives_a_new_key_and_stops_on_an_expired_one() {
        let accounts = [polled(1, "Первый", Some("Первый/старый")), polled(2, "Второй", Some("Второй/старый"))];
        let mut puuids = ApiPuuids::new();
        // Сменили ключ: прежние номера «чужие» — ищем заново, но только один раз.
        assert_eq!(playing(&accounts, &mut puuids, "новый").await, (vec![1, 2], 6, None));
        assert_eq!(playing(&accounts, &mut puuids, "новый").await, (vec![1, 2], 2, None));
        // Ключ истёк — остальных спрашивать незачем, а окно должно об этом узнать.
        assert_eq!(playing(&accounts, &mut puuids, "истёк").await, (vec![], 1, Some(AppError::InvalidApiKey)));
    }

    #[test]
    fn refresh_guard_blocks_duplicates_until_dropped() {
        let set = Arc::default();
        let first = RefreshGuard::acquire(&set, 7);
        assert!(first.is_some());
        assert!(RefreshGuard::acquire(&set, 7).is_none(), "второй guard не выдаётся");
        assert!(RefreshGuard::acquire(&set, 8).is_some(), "другой аккаунт — можно");
        drop(first);
        assert!(RefreshGuard::acquire(&set, 7).is_some(), "после drop снова можно");
    }
}
