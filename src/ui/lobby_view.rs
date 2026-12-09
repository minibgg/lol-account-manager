//! Вкладка «Лобби» в стиле терминала: ваша группа, команда в выборе чемпионов и в игре —
//! таблицей с рангами. Щелчок по строке — профиль игрока на op.gg; клавиши `c` —
//! скопировать ники, `o` — мультипоиск op.gg (они же — подсказки в нижней строке окна).
//!
//! Пометки после ника: «↺3» — вы уже играли с ним (или против него) 3 раза, по архиву игр
//! всех ваших аккаунтов; «смурф?» — новый аккаунт, который играет как опытный. Подробности —
//! в подсказке при наведении на строку. Противники, которые, похоже, играют вместе (общие
//! игры за одну команду в истории), подкрашены цветом своей пати; порядок строк не меняется.
//! Пока лобби нет — расписание турниров Clash.

use eframe::egui::{self, Align, Color32, CursorIcon, Layout, Rect, RichText, Sense, Stroke, pos2, vec2};

use crate::clash::ClashDay;
use crate::lobby::{self, Encounters, EnemyPlayer, LobbyPhase, LobbyPlayer, LobbyState, MetGame, RecentForm};
use crate::riot::{RankedStats, Region, RiotId};
use crate::storage::unix_now;
use crate::ui::format;
use crate::ui::terminal::{self, FONT, ROW_HEIGHT, job};
use crate::ui::theme::{self, white};

/// Ширины колонок: позиция, игрок, чемпион, solo/duo, flex; дальше — уровень.
const COLUMNS: [f32; 5] = [96.0, 260.0, 150.0, 190.0, 190.0];
const HEADERS: [&str; 6] = ["поз", "игрок", "чемпион", "solo/duo 5×5", "flex 5×5", "ур."];
/// Противники: позиция, игрок, чемпион, solo/duo, игры на этом чемпионе; дальше — форма.
const ENEMY_COLUMNS: [f32; 5] = [96.0, 240.0, 150.0, 180.0, 150.0];
const ENEMY_HEADERS: [&str; 6] = ["поз", "игрок", "чемпион", "solo/duo 5×5", "на чемпионе", "последние игры"];

/// Riot ID для `c` / `o`: противники, если идёт игра и они известны, иначе игроки лобби.
pub fn riot_ids(state: &LobbyState) -> Vec<RiotId> {
    if !state.enemies.is_empty() {
        return state.enemies.iter().filter_map(|p| p.riot_id.clone()).collect();
    }
    state.players.iter().filter_map(|p| p.riot_id.clone()).collect()
}

/// Скопировать ники через запятую. Возвращает сообщение для нижней строки.
pub fn copy_names(ctx: &egui::Context, state: &LobbyState) -> Result<&'static str, &'static str> {
    let ids = riot_ids(state);
    if ids.is_empty() {
        return Err("В лобби пока нет игроков с известными никами");
    }
    let names: Vec<String> = ids.iter().map(ToString::to_string).collect();
    ctx.copy_text(names.join(", "));
    Ok("Ники скопированы")
}

/// Открыть всех игроков на op.gg одной ссылкой.
pub fn open_multisearch(ctx: &egui::Context, state: &LobbyState, region: Option<Region>) -> Result<&'static str, &'static str> {
    let ids = riot_ids(state);
    match region {
        _ if ids.is_empty() => Err("В лобби пока нет игроков с известными никами"),
        None => Err("Сервер неизвестен: клиент League не подключён"),
        Some(region) => {
            ctx.open_url(egui::OpenUrl::new_tab(lobby::opgg_multisearch_url(region, &ids)));
            Ok("Мультипоиск op.gg открыт в браузере")
        }
    }
}

/// Рисует вкладку. `region` — сервер клиента League (для ссылок на op.gg), `schedule` —
/// ближайшие дни Clash (показываются, пока лобби нет), `auto_accept` — галочка
/// «автопринятие» в шапке (окно само сохраняет её, если она изменилась).
/// Возвращает, что сделали щелчком по игроку.
pub fn show(
    ui: &mut egui::Ui,
    state: &LobbyState,
    region: Option<Region>,
    schedule: &[ClashDay],
    auto_accept: &mut bool,
) -> LobbyAction {
    let found = state.players.iter().filter(|p| p.riot_id.is_some()).count();
    header(ui, state, found, auto_accept);
    if let Some(problem) = &state.problem {
        ui.label(RichText::new(format!("! {problem}")).font(theme::mono(12.0)).color(theme::AMBER_TEXT));
    }
    ui.add_space(10.0);

    if state.players.is_empty() && state.enemies.is_empty() {
        empty_state(ui, state.phase);
        if !schedule.is_empty() {
            ui.add_space(14.0);
            clash_schedule(ui, schedule);
        }
        return LobbyAction::None;
    }
    let mut action = LobbyAction::None;
    egui::ScrollArea::vertical()
        .id_salt("lobby_page")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let both = !state.players.is_empty() && !state.enemies.is_empty();
            if !state.enemies.is_empty() {
                section_title(ui, "противники", theme::RED_TEXT);
                enemy_table(ui, &state.enemies, region, &mut action);
                ui.add_space(14.0);
            }
            if !state.players.is_empty() {
                if both {
                    section_title(ui, "ваша команда", theme::ACCENT_TEXT);
                }
                table(ui, state, region, &mut action);
            }
        });
    action
}

/// Что сделали щелчком на вкладке «Лобби».
pub enum LobbyAction {
    None,
    /// Открыли профиль игрока на op.gg (в браузере).
    OpenedProfile,
    /// Выбрали общую игру — открыть «Подробности игры».
    OpenMatch(Box<MetGame>),
}

fn section_title(ui: &mut egui::Ui, title: &str, color: Color32) {
    ui.label(RichText::new(title).font(theme::mono(12.5)).color(color));
    ui.add_space(4.0);
}

/// Шапка таблицы: названия колонок и черта под ними.
/// `inset` — отступ слева (у противников под ним полоска пати).
fn table_head(ui: &mut egui::Ui, headers: &[&str], columns: &[f32], inset: f32) {
    let font = theme::mono(FONT);
    let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
    let painter = ui.painter();
    let mut x = head.left() + inset;
    for (index, title) in headers.iter().enumerate() {
        painter.text(pos2(x, head.center().y), egui::Align2::LEFT_CENTER, *title, font.clone(), theme::TEXT_HINT);
        x += columns.get(index).copied().unwrap_or(0.0);
    }
    painter.hline(head.x_range(), head.bottom() - 0.5, Stroke::new(1.0, theme::BORDER));
    ui.add_space(4.0);
}

/// Строка таблицы, по которой можно щёлкнуть. `notes` — пояснения к пометкам (смурф и
/// т. п.) для подсказки. Если вы уже играли с ним — при наведении таблица общих игр,
/// по щелчку она же в меню: щелчок по игре открывает «Подробности игры», внизу — op.gg.
/// Без общих игр щелчок сразу открывает op.gg. Возвращает (место строки, наведена ли).
fn link_row(
    ui: &mut egui::Ui,
    region: Option<Region>,
    riot_id: Option<&RiotId>,
    notes: &[String],
    met: Option<&Encounters>,
    action: &mut LobbyAction,
) -> (Rect, bool) {
    let link = match (region, riot_id) {
        (Some(region), Some(id)) => Some(lobby::opgg_profile_url(region, id)),
        _ => None,
    };
    let met = met.filter(|m| !m.recent.is_empty());
    let sense = if link.is_some() || met.is_some() { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), sense);
    let hint = notes.join("\n\n");

    let Some(met) = met else {
        // Общих игр нет: обычная подсказка, щелчок — профиль на op.gg.
        let Some(url) = link else {
            if !hint.is_empty() {
                response.on_hover_text(hint);
            }
            return (rect, false);
        };
        let hint = if hint.is_empty() {
            "Щелчок — профиль на op.gg".to_string()
        } else {
            format!("{hint}\n\nЩелчок — профиль на op.gg")
        };
        let response = response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(hint);
        if response.clicked() {
            ui.ctx().open_url(egui::OpenUrl::new_tab(url));
            *action = LobbyAction::OpenedProfile;
        }
        return (rect, response.hovered());
    };

    let now = unix_now();
    let open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&response));
    let mut response = response.on_hover_cursor(CursorIcon::PointingHand);
    // Пока меню открыто, та же таблица в подсказке только мешала бы.
    if !open {
        response = response.on_hover_ui(|ui| {
            ui.set_width(MET_WIDTH);
            met_panel(ui, met, now, false);
            for note in notes {
                ui.add_space(6.0);
                ui.label(RichText::new(note).font(theme::mono(11.5)).color(theme::AMBER_TEXT));
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new("щелчок — выбрать игру и открыть подробности")
                    .font(theme::mono(11.0))
                    .color(theme::TEXT_HINT),
            );
        });
    }
    let hovered = response.hovered();
    egui::Popup::menu(&response).show(|ui| {
        ui.set_width(MET_WIDTH);
        if let Some(game) = met_panel(ui, met, now, true) {
            *action = LobbyAction::OpenMatch(Box::new(game.clone()));
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("щелчок по игре — подробности")
                    .font(theme::mono(11.0))
                    .color(theme::TEXT_HINT),
            );
            if let Some(url) = &link {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let text = RichText::new("профиль на op.gg ↗").font(theme::mono(11.5)).color(theme::ACCENT_TEXT);
                    if ui.add(egui::Button::new(text).frame(false)).clicked() {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(url.clone()));
                        *action = LobbyAction::OpenedProfile;
                    }
                });
            }
        });
    });
    (rect, hovered)
}

/// Ширина таблицы общих игр (подсказка и меню строки лобби).
const MET_WIDTH: f32 = 770.0;
/// Цветная полоска слева и отступ после неё.
const MET_BAR: f32 = 12.0;
/// Колонки: когда, исход, сторона, он, вы, аккаунт; дальше — режим.
const MET_COLUMNS: [f32; 6] = [84.0, 80.0, 62.0, 118.0, 164.0, 140.0];
const MET_HEADERS: [&str; 7] = ["когда", "исход", "", "он на", "вы на", "ваш аккаунт", "режим"];
const MET_ROW_HEIGHT: f32 = 24.0;

/// Итог «↺3 уже встречались · вместе 2 (побед 1) · против 1 (побед 0)» и таблица общих
/// игр. `clickable` — строки нажимаются (меню по щелчку); в подсказке — только смотреть.
/// Возвращает игру, по которой щёлкнули.
fn met_panel<'a>(ui: &mut egui::Ui, met: &'a Encounters, now: i64, clickable: bool) -> Option<&'a MetGame> {
    let mut summary = vec![
        (format!("{} ", met.mark()), theme::AMBER_TEXT),
        (format!("уже встречались: {}", lobby::games_count(met.games())), theme::TEXT),
    ];
    if met.with > 0 {
        summary.push((format!(" · вместе {} (побед {})", met.with, met.with_wins), theme::TEXT_MUTED));
    }
    if met.against > 0 {
        summary.push((format!(" · против {} (побед {})", met.against, met.against_wins), theme::TEXT_MUTED));
    }
    let summary: Vec<(&str, Color32)> = summary.iter().map(|(t, c)| (t.as_str(), *c)).collect();
    ui.label(job(&summary, &theme::mono(FONT)));
    ui.add_space(6.0);

    let font = theme::mono(11.5);
    let (head, _) = ui.allocate_exact_size(vec2(MET_WIDTH, 18.0), Sense::hover());
    let painter = ui.painter();
    let mut x = head.left() + MET_BAR;
    for (index, title) in MET_HEADERS.iter().enumerate() {
        painter.text(pos2(x, head.center().y), egui::Align2::LEFT_CENTER, *title, font.clone(), theme::TEXT_HINT);
        x += MET_COLUMNS.get(index).copied().unwrap_or(0.0);
    }
    painter.hline(head.x_range(), head.bottom() - 0.5, Stroke::new(1.0, theme::BORDER));

    let mut picked = None;
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.add_space(2.0);
        for game in &met.recent {
            let sense = if clickable { Sense::click() } else { Sense::hover() };
            let (rect, response) = ui.allocate_exact_size(vec2(MET_WIDTH, MET_ROW_HEIGHT), sense);
            met_row(ui, rect, game, now, clickable && response.hovered());
            if clickable && response.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                picked = Some(game);
            }
        }
    });
    let total = met.games() as usize;
    if total > met.recent.len() {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("показаны последние {} из {total}", met.recent.len()))
                .font(font)
                .color(theme::TEXT_HINT),
        );
    }
    picked
}

/// Строка общей игры: «▌ 5 дн. назад  победа  против  ари  экко 7/2/5  Main#RU1  ранговая».
fn met_row(ui: &egui::Ui, rect: Rect, game: &MetGame, now: i64, hovered: bool) {
    let summary = &game.summary;
    let (result, result_color, tint) = if summary.remake {
        ("ремейк", theme::TEXT_MUTED, theme::TEXT_HINT)
    } else if game.won {
        ("победа", theme::GREEN_TEXT, theme::GREEN)
    } else {
        ("поражение", theme::RED_TEXT, theme::RED)
    };
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2, theme::alpha(tint, if hovered { 40 } else { 16 }));
    painter.rect_filled(Rect::from_min_size(rect.min, vec2(3.0, rect.height())), 0, tint);

    let side = if game.same_team { ("вместе", theme::TEXT) } else { ("против", theme::AMBER_TEXT) };
    let him = if game.champion.is_empty() { "—".to_string() } else { game.champion.to_lowercase() };
    let mine = if summary.me.champion.is_empty() { "?".to_string() } else { summary.me.champion.to_lowercase() };
    let cells: [Vec<(String, Color32)>; 7] = [
        vec![(lobby::days_ago(summary.played_at, now), theme::TEXT_MUTED)],
        vec![(result.to_string(), result_color)],
        vec![(side.0.to_string(), side.1)],
        vec![(him, theme::TEXT)],
        vec![(mine, theme::TEXT), (format!(" {}", summary.kda()), theme::TEXT_MUTED)],
        vec![(game.account.clone(), theme::TEXT_MUTED)],
        vec![(summary.queue_label().to_lowercase(), theme::TEXT_HINT)],
    ];
    let font = theme::mono(11.5);
    let mut x = rect.left() + MET_BAR;
    for (index, parts) in cells.iter().enumerate() {
        let width = MET_COLUMNS.get(index).copied().unwrap_or(rect.right() - x);
        // Длинный ник или название режима обрезаем по своей колонке.
        let clip = Rect::from_x_y_ranges(x..=(x + width - 6.0), rect.y_range());
        let parts: Vec<(&str, Color32)> = parts.iter().map(|(t, c)| (t.as_str(), *c)).collect();
        let cell_painter = painter.with_clip_rect(clip);
        let galley = cell_painter.layout_job(job(&parts, &font));
        cell_painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT);
        x += width;
    }
}

/// Таблица противников.
fn enemy_table(ui: &mut egui::Ui, enemies: &[EnemyPlayer], region: Option<Region>, action: &mut LobbyAction) {
    table_head(ui, &ENEMY_HEADERS, &ENEMY_COLUMNS, PREMADE_INSET);
    ui.push_id("lobby_enemies", |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for enemy in enemies {
            let smurf = lobby::smurf_hint(enemy.profile.as_ref(), enemy.form.as_ref());
            let mut notes = notes(enemy.met.as_ref(), smurf.as_deref());
            notes.extend(enemy.premade.as_ref().map(premade_note));
            let (rect, hovered) = link_row(ui, region, enemy.riot_id.as_ref(), &notes, enemy.met.as_ref(), action);
            enemy_row(ui, rect, enemy, smurf.is_some(), hovered);
        }
    });
}

/// Отступ слева у строк противников: под ним полоска пати.
const PREMADE_INSET: f32 = 10.0;
/// Цвета пати в команде (в одной команде больше двух пати не бывает).
const PREMADE_COLORS: [Color32; 2] = [Color32::from_rgb(0x5C, 0xC8, 0xE0), Color32::from_rgb(0xC0, 0x8B, 0xF0)];

/// «Похоже, играет вместе с Ник на Ари: 6 общих игр за одну команду среди последних».
fn premade_note(premade: &lobby::Premade) -> String {
    let mates: Vec<String> = premade
        .mates
        .iter()
        .map(|(who, games)| format!("{who} ({})", lobby::games_count(*games)))
        .collect();
    format!(
        "Похоже, играет вместе с: {}. Это общие игры за одну команду среди последних {} — \
         догадка по истории, а не данные клиента.",
        mates.join(", "),
        crate::riot::models::FETCH_MATCHES
    )
}

/// Пояснения к пометкам строки — для подсказки при наведении.
fn notes(met: Option<&Encounters>, smurf: Option<&str>) -> Vec<String> {
    let mut notes = Vec::new();
    // С общими играми встречи показывает таблица (см. `met_panel`), без них — текст.
    if let Some(met) = met.filter(|m| m.recent.is_empty()) {
        notes.push(met.describe(unix_now()));
    }
    if let Some(smurf) = smurf {
        notes.push(format!("{smurf} Это только догадка по цифрам."));
    }
    notes
}

/// Пометки после ника: « ↺3», « смурф?».
fn marks(met: Option<&Encounters>, smurf: bool) -> Vec<(String, Color32)> {
    let mut marks = Vec::new();
    if let Some(met) = met {
        marks.push((format!(" {}", met.mark()), theme::AMBER_TEXT));
    }
    if smurf {
        marks.push((" смурф?".to_string(), theme::RED_TEXT));
    }
    marks
}

/// «3 игры · 67%»; ни одной игры на нём среди последних — «0 из 20» (возможно, первая).
pub(crate) fn champion_form(form: Option<&RecentForm>) -> (String, Color32) {
    match form {
        None => ("…".into(), theme::TEXT_HINT),
        Some(f) if f.games == 0 => ("нет игр".into(), theme::TEXT_HINT),
        Some(f) if f.champion_games == 0 => (format!("0 из {}", f.games), theme::AMBER_TEXT),
        Some(f) => {
            let wr = f.champion_wins * 100 / f.champion_games;
            let color = if f.champion_games * 4 >= f.games { theme::ACCENT_TEXT } else { theme::TEXT };
            (format!("{} · {wr}%", lobby::games_count(f.champion_games)), color)
        }
    }
}

/// «55% из 20 · kda 3.1 · ▲3».
pub(crate) fn recent_form(form: Option<&RecentForm>) -> Vec<(String, Color32)> {
    let Some(f) = form else {
        return vec![("загружаю…".into(), theme::TEXT_HINT)];
    };
    let Some(wr) = f.winrate() else {
        return vec![("—".into(), theme::TEXT_HINT)];
    };
    let wr_color = match wr {
        60.. => theme::GREEN_TEXT,
        0..=40 => theme::RED_TEXT,
        _ => theme::TEXT,
    };
    let mut parts = vec![
        (format!("{wr}%"), wr_color),
        (format!(" из {} · kda {:.1}", f.games, f.kda()), theme::TEXT_MUTED),
    ];
    match f.streak {
        3.. => parts.push((format!(" · ▲{}", f.streak), theme::GREEN_TEXT)),
        ..=-3 => parts.push((format!(" · ▼{}", -f.streak), theme::RED_TEXT)),
        _ => {}
    }
    parts
}

/// Строка противника: «бот  ник#тег  джинкс  алмаз II 64lp · 120W  3 игры · 67%  55% из 20 …».
fn enemy_row(ui: &egui::Ui, rect: Rect, enemy: &EnemyPlayer, smurf: bool, hovered: bool) {
    let painter = ui.painter_at(rect);
    // Пати: строка подкрашена цветом группы, слева — полоска того же цвета.
    if let Some(premade) = &enemy.premade {
        let color = PREMADE_COLORS[premade.group % PREMADE_COLORS.len()];
        painter.rect_filled(rect, 0, theme::alpha(color, 20));
        painter.rect_filled(Rect::from_min_size(rect.min, vec2(3.0, rect.height())), 0, color);
    }
    if hovered {
        painter.rect_filled(rect, 0, white(7));
    }
    let font = theme::mono(FONT);
    let ranked = enemy.profile.as_ref().map(|p| &p.ranked);
    let (solo, solo_color) = rank_cell(ranked.map(|r| r.solo.as_ref()));
    let position = enemy.position.map(|p| p.label().to_lowercase()).unwrap_or_else(|| "—".into());
    let champion = enemy.champion.as_deref().map(str::to_lowercase).unwrap_or_else(|| "—".into());
    let (on_champion, on_champion_color) = champion_form(enemy.form.as_ref());
    let form = recent_form(enemy.form.as_ref());
    let form: Vec<(&str, Color32)> = form.iter().map(|(t, c)| (t.as_str(), *c)).collect();
    let mut name = match &enemy.riot_id {
        Some(id) => vec![
            (id.game_name.clone(), theme::TEXT),
            (format!("#{}", id.tag_line), theme::TEXT_MUTED),
        ],
        None => vec![("загружаю…".into(), theme::TEXT_HINT)],
    };
    name.extend(marks(enemy.met.as_ref(), smurf));
    let name: Vec<(&str, Color32)> = name.iter().map(|(t, c)| (t.as_str(), *c)).collect();

    let cells = [
        job(&[(&position, theme::TEXT_MUTED)], &font),
        job(&name, &font),
        job(&[(&champion, theme::TEXT)], &font),
        job(&[(&solo, solo_color)], &font),
        job(&[(&on_champion, on_champion_color)], &font),
        job(&form, &font),
    ];
    let mut x = rect.left() + PREMADE_INSET;
    for (index, mut cell) in cells.into_iter().enumerate() {
        let width = ENEMY_COLUMNS.get(index).copied().unwrap_or(rect.right() - x) - 8.0;
        cell.wrap = egui::text::TextWrapping::truncate_at_width(width.max(8.0));
        let galley = painter.layout_job(cell);
        painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT);
        x += ENEMY_COLUMNS.get(index).copied().unwrap_or(0.0);
    }
}

/// «лобби · выбор чемпионов    найдено 4/5  [✓] автопринятие» и строка пояснения под ним.
fn header(ui: &mut egui::Ui, state: &LobbyState, found: usize, auto_accept: &mut bool) {
    let (phase, subtitle) = match state.phase {
        LobbyPhase::NoClient => (None, "клиент League не запущен"),
        LobbyPhase::Idle => (None, "вы не в лобби"),
        LobbyPhase::Party => (Some("группа"), "игроки, которые сейчас с вами в группе"),
        LobbyPhase::Queue => (Some("поиск игры"), "ваша группа"),
        LobbyPhase::ChampSelect => (
            Some("выбор чемпионов"),
            if found >= state.players.len() && found > 0 {
                "союзники определены"
            } else {
                "ищу имена союзников…"
            },
        ),
        LobbyPhase::InGame => (
            Some("игра идёт"),
            if !state.enemies.is_empty() {
                "противники: ранг, игры на этом чемпионе и форма по последним 20 играм"
            } else if state.players.is_empty() {
                "клиент League в игре"
            } else {
                "ваша команда"
            },
        ),
    };
    let font = theme::mono(12.5);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        ui.label(RichText::new("лобби").font(font.clone()).color(theme::TEXT));
        if let Some(phase) = phase {
            ui.label(RichText::new(phase).font(font.clone()).color(theme::ACCENT_TEXT));
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let color = if *auto_accept { theme::TEXT } else { theme::TEXT_HINT };
            ui.checkbox(auto_accept, RichText::new("автопринятие").font(font.clone()).color(color))
                .on_hover_text("Когда клиент покажет «Игра найдена», нажать «Принять» автоматически");
            if !state.players.is_empty() {
                let all = found == state.players.len();
                let color = if all { theme::GREEN_TEXT } else { theme::ACCENT_TEXT };
                ui.label(
                    RichText::new(format!("найдено {found}/{}", state.players.len()))
                        .font(font.clone())
                        .color(color),
                );
            }
        });
    });
    ui.label(RichText::new(subtitle).font(theme::mono(11.5)).color(theme::TEXT_HINT));
}

/// Клиент не запущен или вы не в лобби: пара строк пояснения.
fn empty_state(ui: &mut egui::Ui, phase: LobbyPhase) {
    let (mark, color, title, text) = match phase {
        LobbyPhase::NoClient => (
            "○",
            theme::AMBER_TEXT,
            "клиент League не запущен",
            "Запустите клиент — здесь появятся ваша группа и союзники в выборе чемпионов.",
        ),
        LobbyPhase::InGame => (
            "●",
            theme::ACCENT_TEXT,
            "идёт игра",
            "Союзники с рангами показываются во время выбора чемпионов. \
             После игры здесь появится следующее лобби.",
        ),
        _ => (
            "·",
            theme::TEXT_MUTED,
            "ждём начала игры",
            "Когда начнётся выбор чемпионов, здесь появятся союзники с рангами — \
             и в ранговых играх, где клиент скрывает их имена.",
        ),
    };
    egui::Frame::new()
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let font = theme::mono(FONT);
            ui.label(job(&[(mark, color), (" ", color), (title, theme::TEXT)], &font));
            ui.add(egui::Label::new(RichText::new(text).font(theme::mono(12.0)).color(theme::TEXT_MUTED)).wrap());
        });
}

/// Ближайшие дни Clash: «вс 22 нояб, 19:00  через 3 ч  worlds 2024 · день 2  вы в команде».
fn clash_schedule(ui: &mut egui::Ui, days: &[ClashDay]) {
    ui.label(RichText::new("clash").font(theme::mono(12.5)).color(theme::ACCENT_TEXT));
    ui.add_space(4.0);
    let now = unix_now();
    let font = theme::mono(FONT);
    for day in days {
        let mut parts: Vec<(String, Color32)> = vec![
            (format::local_datetime(day.start), theme::TEXT),
            (format!("   {}", format::until(day.start, now)), theme::TEXT_MUTED),
        ];
        let mut about = Vec::new();
        if !day.name.is_empty() {
            about.push(day.name.clone());
        }
        let day_label = day.day_label();
        if !day_label.is_empty() {
            about.push(day_label);
        }
        if !about.is_empty() {
            parts.push((format!("   {}", about.join(" · ")), theme::TEXT_MUTED));
        }
        let (status, color) = if day.registered {
            ("вы в команде".to_string(), theme::GREEN_TEXT)
        } else if day.lock_in_open(now) {
            ("идёт подтверждение участия".to_string(), theme::ACCENT_TEXT)
        } else if day.lock_in > now {
            (format!("подтверждение {}", format::until(day.lock_in, now)), theme::TEXT_HINT)
        } else {
            (String::new(), theme::TEXT_HINT)
        };
        if !status.is_empty() {
            parts.push((format!("   {status}"), color));
        }
        let parts: Vec<(&str, Color32)> = parts.iter().map(|(t, c)| (t.as_str(), *c)).collect();
        ui.label(job(&parts, &font));
    }
}

/// «алмаз II 64lp · 52%» / «алмаз II 64lp · 119 побед» (поражения чужих аккаунтов клиент скрывает).
pub(crate) fn rank_cell(stats: Option<Option<&RankedStats>>) -> (String, Color32) {
    match stats {
        None => ("—".into(), theme::TEXT_HINT),
        Some(None) => ("без ранга".into(), theme::TEXT_HINT),
        Some(Some(s)) => {
            let extra = match s.winrate() {
                Some(wr) => format!(" · {wr:.0}%"),
                None => format!(" · {}W", s.wins),
            };
            (format!("{}{extra}", terminal::rank_text(s)), theme::tier_color(Some(s.tier)))
        }
    }
}

/// Таблица игроков.
fn table(ui: &mut egui::Ui, state: &LobbyState, region: Option<Region>, action: &mut LobbyAction) {
    table_head(ui, &HEADERS, &COLUMNS, 0.0);
    ui.push_id("lobby_table", |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for player in &state.players {
            // У союзников истории нет — смурфа видно только по уровню и рангу.
            let smurf = (!player.is_self)
                .then(|| lobby::smurf_hint(player.profile.as_ref(), None))
                .flatten();
            let notes = notes(player.met.as_ref(), smurf.as_deref());
            let (rect, hovered) = link_row(ui, region, player.riot_id.as_ref(), &notes, player.met.as_ref(), action);
            row(ui, rect, player, smurf.is_some(), hovered);
        }
    });
}

/// Строка игрока: «мид  quiet otter#00ex (вы)  экко  алмаз II 86lp · 52%  …  469».
fn row(ui: &egui::Ui, rect: Rect, player: &LobbyPlayer, smurf: bool, hovered: bool) {
    let painter = ui.painter_at(rect);
    if hovered {
        painter.rect_filled(rect, 0, white(7));
    }
    let font = theme::mono(FONT);
    let profile = player.profile.as_ref();
    let ranked = profile.map(|p| &p.ranked);
    let (solo, solo_color) = rank_cell(ranked.map(|r| r.solo.as_ref()));
    let (flex, flex_color) = rank_cell(ranked.map(|r| r.flex.as_ref()));
    let position = player.position.map(|p| p.label().to_lowercase()).unwrap_or_else(|| "—".into());
    let champion = player
        .champion
        .as_deref()
        .map(str::to_lowercase)
        .unwrap_or_else(|| "не выбран".into());
    let level = profile.map(|p| p.summoner_level.to_string()).unwrap_or_default();

    let name = match &player.riot_id {
        Some(id) => {
            let mut parts = vec![
                (id.game_name.clone(), theme::TEXT),
                (format!("#{}", id.tag_line), theme::TEXT_MUTED),
            ];
            if player.is_self {
                parts.push((" (вы)".into(), theme::ACCENT_TEXT));
            }
            parts.extend(marks(player.met.as_ref(), smurf));
            parts
        }
        None => vec![("скрытый игрок".into(), theme::TEXT_HINT)],
    };
    let name: Vec<(&str, Color32)> = name.iter().map(|(t, c)| (t.as_str(), *c)).collect();
    let champion_color = if player.champion.is_some() { theme::TEXT } else { theme::TEXT_HINT };

    let cells = [
        job(&[(&position, theme::TEXT_MUTED)], &font),
        job(&name, &font),
        job(&[(&champion, champion_color)], &font),
        job(&[(&solo, solo_color)], &font),
        job(&[(&flex, flex_color)], &font),
        job(&[(&level, theme::TEXT_MUTED)], &font),
    ];
    let mut x = rect.left();
    for (index, mut cell) in cells.into_iter().enumerate() {
        let width = COLUMNS.get(index).copied().unwrap_or(rect.right() - x) - 8.0;
        cell.wrap = egui::text::TextWrapping::truncate_at_width(width.max(8.0));
        let galley = painter.layout_job(cell);
        painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT);
        x += COLUMNS.get(index).copied().unwrap_or(0.0);
    }
    // «Вы» — тонкая янтарная черта слева, как метка в терминале.
    if player.is_self {
        ui.painter()
            .vline(rect.left() - 6.0, rect.y_range().shrink(5.0), Stroke::new(2.0, theme::ACCENT));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_and_notes() {
        let met = Encounters {
            with: 1,
            with_wins: 1,
            against: 2,
            last_at: unix_now(),
            last_account: "Main#RU1".into(),
            ..Encounters::default()
        };
        let texts: Vec<String> = marks(Some(&met), true).into_iter().map(|(t, _)| t).collect();
        assert_eq!(texts, [" ↺3", " смурф?"]);
        assert!(marks(None, false).is_empty());
        let notes = notes(Some(&met), Some("Похоже на смурфа: уровень 30."));
        assert_eq!(notes.len(), 2);
        assert!(notes[0].contains("Main#RU1") && notes[0].contains("сегодня"), "{}", notes[0]);
    }

    /// Таблицы с пометками и расписание Clash рисуются без паники.
    #[test]
    fn page_draws_with_marks_and_schedule() {
        let ctx = egui::Context::default();
        let draw = |state: &LobbyState, schedule: &[ClashDay]| {
            ctx.run_ui(egui::RawInput::default(), |ui| {
                show(ui, state, Some(Region::Ru), schedule, &mut false);
            })
            .drop_without_applying_deltas();
        };
        let now = unix_now();
        let day = ClashDay {
            name: "bilgewater".into(),
            day: 1,
            days: 2,
            lock_in: now - 3600,
            start: now + 86_400,
            ..ClashDay::default()
        };
        draw(&LobbyState::default(), &[day.clone(), ClashDay { registered: true, ..day }]);
        let met = Encounters {
            against: 1,
            last_at: now,
            ..Encounters::default()
        };
        let state = LobbyState {
            phase: LobbyPhase::InGame,
            players: vec![LobbyPlayer {
                riot_id: RiotId::parse("Pal#RU1").ok(),
                met: Some(met.clone()),
                ..LobbyPlayer::default()
            }],
            enemies: vec![EnemyPlayer {
                riot_id: RiotId::parse("Foe#RU1").ok(),
                met: Some(met),
                premade: Some(lobby::Premade {
                    group: 1,
                    mates: vec![("Mate на Ари".into(), 3)],
                }),
                ..EnemyPlayer::default()
            }],
            ..LobbyState::default()
        };
        draw(&state, &[]);
    }

    #[test]
    fn champion_form_marks_first_time_and_main() {
        let form = |games, champion_games, champion_wins| RecentForm {
            games,
            wins: games / 2,
            champion_games,
            champion_wins,
            ..RecentForm::default()
        };
        assert_eq!(champion_form(None).0, "…");
        assert_eq!(champion_form(Some(&form(20, 0, 0))), ("0 из 20".into(), theme::AMBER_TEXT));
        assert_eq!(champion_form(Some(&form(20, 12, 9))), ("12 игр · 75%".into(), theme::ACCENT_TEXT));
        assert_eq!(champion_form(Some(&form(20, 2, 1))).0, "2 игры · 50%");
    }

    #[test]
    fn enemies_are_the_target_for_keys() {
        let id = |name: &str| RiotId::parse(&format!("{name}#RU1")).ok();
        let mut state = LobbyState {
            players: vec![LobbyPlayer {
                riot_id: id("Союзник"),
                ..LobbyPlayer::default()
            }],
            ..LobbyState::default()
        };
        assert_eq!(riot_ids(&state)[0].game_name, "Союзник");
        state.enemies = vec![EnemyPlayer {
            riot_id: id("Враг"),
            ..EnemyPlayer::default()
        }];
        assert_eq!(riot_ids(&state)[0].game_name, "Враг");
    }
}
