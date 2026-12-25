//! Сквозная проверка фонового потока (шаг 4): команды → события.
//!
//! Добавление аккаунта с логином и паролем, копирование в буфер обмена, автоочистка
//! буфера, удаление аккаунта вместе с записью в хранилище паролей. Отдельно — настройки
//! автобана: переживают ли они перезапуск.
//!
//! Использует НАСТОЯЩИЕ буфер обмена и хранилище паролей (с отдельным временным именем
//! сервиса и временной базой), поэтому по умолчанию пропускается. Запуск:
//!   cargo test --test backend_e2e -- --ignored
//! Текст, который был в буфере обмена до теста, в конце возвращается на место.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui;
use lol_account_manager::backend::{Backend, BackendConfig, DRAFT_SETTING};
use lol_account_manager::draft::{BanSlot, DraftSettings};
use lol_account_manager::error::AppError;
use lol_account_manager::messages::{Command, CredentialKind, Event};
use lol_account_manager::riot::{Region, RiotId};
use lol_account_manager::storage::{AccountInput, Credentials, Secrets, Storage};

const LOGIN: &str = "e2e-login";
const PASSWORD: &str = "e2e пароль ✓ с пробелами ";

/// Фоновый поток с базой в этой папке: клиент League не ищет, в сеть сам не ходит.
fn start(dir: &Path, secrets: &Secrets) -> Backend {
    let (db_path, secrets) = (dir.join("accounts.db"), secrets.clone());
    let config = BackendConfig {
        open_storage: Box::new(move || Storage::open(&db_path, secrets)),
        clipboard_clear_after: Duration::from_secs(1),
        image_cache_dir: dir.join("images"),
        update_dir: dir.join("updates"),
        auto_update_check: false,
        find_league: false,
    };
    Backend::start_with(egui::Context::default(), config)
}

/// Ждёт событие, для которого `pred` вернёт true; остальные пропускает.
fn wait_for(backend: &mut Backend, what: &str, mut pred: impl FnMut(&Event) -> bool) -> Event {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        while let Some(event) = backend.try_recv() {
            if pred(&event) {
                return event;
            }
        }
        assert!(Instant::now() < deadline, "не дождались события: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Все события за `duration`.
fn collect_for(backend: &mut Backend, duration: Duration) -> Vec<Event> {
    let deadline = Instant::now() + duration;
    let mut events = Vec::new();
    while Instant::now() < deadline {
        while let Some(event) = backend.try_recv() {
            events.push(event);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    events
}

/// Уборка при любом исходе теста (даже при панике в assert): Drop вызывается всегда.
struct Cleanup {
    dir: PathBuf,
    secrets: Secrets,
    secret_ref: Option<String>,
    previous_clipboard: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(secret_ref) = &self.secret_ref {
            let _ = self.secrets.delete_credentials(secret_ref);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
        if let Ok(mut clipboard) = arboard::Clipboard::new() {
            let _ = clipboard.set_text(self.previous_clipboard.clone());
        }
    }
}

#[test]
#[ignore = "использует системный буфер обмена и хранилище паролей"]
fn add_copy_autoclear_delete() {
    let mut clipboard = arboard::Clipboard::new().expect("буфер обмена");
    // Если в буфере не текст (например, картинка), вернуть его потом не получится —
    // не рискуем чужими данными и пропускаем тест.
    let Ok(previous_clipboard) = clipboard.get_text() else {
        eprintln!("В буфере обмена не текст — тест пропущен, чтобы не потерять его содержимое.");
        return;
    };

    let tag = uuid::Uuid::new_v4().simple().to_string();
    let dir = std::env::temp_dir().join(format!("lolam-e2e-{tag}"));
    std::fs::create_dir_all(&dir).unwrap();
    let secrets = Secrets::with_service(&format!("lol-account-manager-e2e-{tag}"));
    let mut cleanup = Cleanup {
        dir: dir.clone(),
        secrets: secrets.clone(),
        secret_ref: None,
        previous_clipboard,
    };

    let mut backend = start(&dir, &secrets);

    // 1. Запуск: в тестовом хранилище ключа нет.
    let ready = wait_for(&mut backend, "Ready", |e| matches!(e, Event::Ready { .. }));
    // Новая база без аккаунтов — новая установка, а не обновление: «что нового» не показываем.
    assert!(matches!(ready, Event::Ready { has_api_key: false, whats_new: false, .. }));

    // 2. Добавление. Клиент League не ищем, ключа нет — аккаунт сохраняется без данных,
    //    с понятной причиной.
    backend.send(Command::AddAccount {
        input: AccountInput {
            riot_id: RiotId::parse("E2eTest#E2E").unwrap(),
            region: Region::Euw,
            note: String::new(),
            tags: vec!["test".into()],
            friend: false,
        },
        credentials: Credentials::new(Some(LOGIN.into()), Some(PASSWORD.into())),
    });
    let added = wait_for(&mut backend, "AccountAdded", |e| {
        matches!(e, Event::AccountAdded { .. } | Event::AddFailed(_))
    });
    let Event::AccountAdded {
        account,
        fetch_error,
    } = added
    else {
        panic!("добавление не удалось: {added:?}");
    };
    cleanup.secret_ref = Some(account.secret_ref.clone());
    assert!(account.has_login && account.has_password);
    assert!(account.cache.is_none());
    assert!(
        matches!(fetch_error, Some(AppError::NoDataSource)),
        "причина без данных: {fetch_error:?}"
    );
    let id = account.id;

    // 3. Пароль → буфер обмена → автоочистка через 1 с.
    backend.send(Command::CopyCredential {
        id,
        kind: CredentialKind::Password,
    });
    wait_for(&mut backend, "CredentialCopied", |e| {
        matches!(e, Event::CredentialCopied { kind: CredentialKind::Password, .. })
    });
    assert_eq!(clipboard.get_text().unwrap(), PASSWORD, "пароль в буфере, пробелы сохранены");
    wait_for(&mut backend, "ClipboardCleared", |e| matches!(e, Event::ClipboardCleared));
    assert_ne!(clipboard.get_text().unwrap_or_default(), PASSWORD, "буфер очищен");

    // 4. Пользователь успел скопировать своё — таймер это НЕ стирает.
    backend.send(Command::CopyCredential {
        id,
        kind: CredentialKind::Login,
    });
    wait_for(&mut backend, "CredentialCopied", |e| matches!(e, Event::CredentialCopied { .. }));
    assert_eq!(clipboard.get_text().unwrap(), LOGIN);
    clipboard.set_text("текст пользователя").unwrap();
    let events = collect_for(&mut backend, Duration::from_millis(1800));
    assert!(
        !events.iter().any(|e| matches!(e, Event::ClipboardCleared)),
        "чужой текст не должен стираться: {events:?}"
    );
    assert_eq!(clipboard.get_text().unwrap(), "текст пользователя");

    // 5. Два копирования подряд: таймер первого не стирает второе раньше времени.
    backend.send(Command::CopyCredential {
        id,
        kind: CredentialKind::Password,
    });
    backend.send(Command::CopyCredential {
        id,
        kind: CredentialKind::Login,
    });
    let events = collect_for(&mut backend, Duration::from_millis(2500));
    let cleared = events.iter().filter(|e| matches!(e, Event::ClipboardCleared)).count();
    assert_eq!(cleared, 1, "очистка ровно одна — по последнему копированию: {events:?}");

    // 6. Удаление: аккаунт и запись в хранилище паролей исчезают.
    backend.send(Command::DeleteAccount(id));
    wait_for(&mut backend, "AccountDeleted", |e| matches!(e, Event::AccountDeleted(i) if *i == id));
    let left = cleanup
        .secrets
        .credentials(&account.secret_ref)
        .expect("чтение хранилища");
    assert!(left.is_empty(), "запись в хранилище паролей удалена");

    // 7. Копирование удалённого аккаунта — понятная ошибка, а не паника.
    backend.send(Command::CopyCredential {
        id,
        kind: CredentialKind::Password,
    });
    let failed = wait_for(&mut backend, "CopyFailed", |e| matches!(e, Event::CopyFailed(_)));
    assert!(matches!(failed, Event::CopyFailed(AppError::AccountMissing)), "{failed:?}");

    drop(backend); // закрытие: фоновый поток должен завершиться (Drop ждёт его)
}

/// Настройки автобана переживают перезапуск. Щёлкают их быстро, а каждая команда выполняется
/// отдельной задачей — остаться должны последние.
#[test]
#[ignore = "спрашивает хранилище паролей"]
fn draft_settings_survive_restart() {
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let dir = std::env::temp_dir().join(format!("lolam-draft-{tag}"));
    std::fs::create_dir_all(&dir).unwrap();
    let secrets = Secrets::with_service(&format!("lol-account-manager-draft-{tag}"));
    let ready = |backend: &mut Backend| match wait_for(backend, "Ready", |e| matches!(e, Event::Ready { .. })) {
        Event::Ready { draft, .. } => draft,
        other => panic!("не то событие: {other:?}"),
    };

    let mut backend = start(&dir, &secrets);
    let mut settings = ready(&mut backend);
    assert_eq!(settings, DraftSettings::default(), "в новой базе всё выключено");
    settings.ban.enabled = true;
    settings.spells.enabled = true;
    for champion in 1..=5 {
        settings.ban.list_mut(BanSlot::Any).add(champion);
        backend.send(Command::SetDraft(Box::new(settings.clone())));
    }
    // Ответа у этой команды нет: смотрим прямо в базу.
    let storage = Storage::open(&dir.join("accounts.db"), secrets.clone()).unwrap();
    let saved = || DraftSettings::from_json(storage.setting(DRAFT_SETTING).unwrap().as_deref());
    let deadline = Instant::now() + Duration::from_secs(10);
    while saved() != settings {
        assert!(Instant::now() < deadline, "в базе осталось: {:?}", saved());
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300)); // не допишет ли старое опоздавшая задача
    assert_eq!(saved(), settings);
    drop(backend);

    let mut backend = start(&dir, &secrets);
    assert_eq!(ready(&mut backend), settings);
    drop(backend);
    drop(storage);
    let _ = std::fs::remove_dir_all(&dir);
}
