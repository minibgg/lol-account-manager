//! Проверка вкладки «Лобби» из консоли: запускает фоновый поток приложения на временной базе
//! и печатает обе команды, когда в клиенте идёт загрузка или игра, — и сколько они грузились.
//!
//!   cargo run --example enemies_check
//!
//! Только чтение (GET к клиенту League); ваша настоящая база и пароли не используются —
//! поэтому пометка «уже встречались» здесь пустая (архив игр временной базы пуст).

use std::time::{Duration, Instant};

use eframe::egui;
use lol_account_manager::backend::{Backend, BackendConfig};
use lol_account_manager::lobby::{self, LobbyPlayer, LobbyState};
use lol_account_manager::messages::Event;
use lol_account_manager::storage::{Secrets, Storage};

fn main() {
    let dir = std::env::temp_dir().join(format!("lolam-enemies-check-{}", std::process::id()));
    let db = dir.join("accounts.db");
    std::fs::create_dir_all(&dir).expect("временная папка");
    let config = BackendConfig {
        open_storage: Box::new(move || Storage::open(&db, Secrets::with_service("lol-account-manager-enemies-check"))),
        clipboard_clear_after: Duration::from_secs(30),
        image_cache_dir: dir.join("images"),
        update_dir: dir.join("updates"),
        auto_update_check: false,
        find_league: true,
    };
    let mut backend = Backend::start_with(egui::Context::default(), config);

    // Игроки приходят по одному — ждём, пока загрузятся все.
    let started = Instant::now();
    let deadline = started + Duration::from_secs(40);
    let mut last: Option<LobbyState> = None;
    'wait: while Instant::now() < deadline {
        while let Some(event) = backend.try_recv() {
            if let Event::Lobby(state) = event {
                let mut everyone = state.enemies.iter().chain(&state.players);
                let done = !state.enemies.is_empty() && everyone.all(|p| p.riot_id.is_some() && !p.history.is_waiting());
                last = Some(state);
                if done {
                    break 'wait;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(backend);
    let _ = std::fs::remove_dir_all(&dir);

    let Some(state) = last else {
        println!("Состояние лобби не пришло за 40 с");
        return;
    };
    println!("Этап: {:?}, очередь {}, загрузка {:.1} с", state.phase, state.queue_id, started.elapsed().as_secs_f32());
    print_team("Противники", &state.enemies);
    print_team("Своя команда", &state.players);
}

fn print_team(title: &str, team: &[LobbyPlayer]) {
    println!("{title}: {}", team.len());
    for player in team {
        let name = player.riot_id.as_ref().map_or("(не загрузился)".to_string(), ToString::to_string);
        let solo = player
            .profile
            .ready()
            .and_then(|p| p.ranked.solo.as_ref())
            .map_or("без ранга".to_string(), |s| format!("{:?} {:?} {} LP", s.tier, s.division, s.lp));
        let history = player.history.ready().map_or("история не загрузилась".to_string(), |history| {
            let form = &history.form;
            format!(
                "на чемпионе {}/{} побед · всего {}% из {} · kda {:.1} · серия {:+} · обычно {} · {:?}",
                form.champion_wins,
                form.champion_games,
                form.winrate().unwrap_or(0),
                form.games,
                form.kda(),
                form.streak,
                history.habits.lane().map_or("—", |lane| lane.label()),
                history.habits.champions
            )
        });
        println!(
            "  {:<10} {name} · {} · {solo} · {history}",
            player.position.map_or("—", |p| p.label()),
            player.champion.as_deref().unwrap_or("—"),
        );
        if let Some(met) = &player.met {
            println!("             {}", met.describe(lol_account_manager::storage::unix_now()).replace('\n', " "));
        }
        if let Some(hint) = lobby::smurf_hint(player.profile.ready()) {
            println!("             {hint}");
        }
    }
}
