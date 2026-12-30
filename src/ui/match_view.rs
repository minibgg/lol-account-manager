//! Игры: общие кусочки для подсказки на строке аккаунта и окно «Подробности игры»
//! (открывается щелчком по игре) — обе команды, K/D/A, урон, золото, CS, предметы.

use eframe::egui::{
    self, Align, Color32, Layout, Margin, Rect, RichText, Sense, Stroke, StrokeKind, Vec2, pos2, vec2,
};

use std::collections::HashMap;

use crate::error::AppError;
use crate::images::ImageKey;
use crate::riot::models::is_arena;
use crate::riot::{
    MatchDetails, MatchSummary, PlayerLine, PlayerStats, RankedQueues, RankedStats, RiotId, TeamDetails,
};
use crate::ruin::{self, Ruin};
use crate::storage::AccountId;
use crate::ui::format;
use crate::ui::image_store::ImageStore;
use crate::ui::theme::{self, Weight, alpha, white};
use crate::ui::widgets::{self, Icon, IconButton, Tone};

// ----- Общие кусочки ----------------------------------------------------------

/// «Победа» / «Поражение» / «Ремейк» и цвет текста.
pub fn result_label(win: bool, remake: bool) -> (&'static str, Color32) {
    if remake {
        ("Ремейк", theme::TEXT_MUTED)
    } else if win {
        ("Победа", theme::GREEN_TEXT)
    } else {
        ("Поражение", theme::RED_TEXT)
    }
}

/// Цвет полоски результата под иконкой.
pub fn result_color(win: bool, remake: bool) -> Color32 {
    if remake {
        theme::TEXT_HINT
    } else if win {
        theme::GREEN
    } else {
        theme::RED
    }
}

/// Название чемпиона, а если неизвестно — номер.
pub fn champion_name(stats: &PlayerStats) -> String {
    if stats.champion.is_empty() {
        format!("чемпион #{}", stats.champion_id)
    } else {
        stats.champion.clone()
    }
}

/// «30:19».
pub fn duration(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// «32 145» — разряды через пробел, как принято по-русски.
pub fn number(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(ch);
    }
    out
}

/// KDA от 5 — золотой, от 3 — синий, иначе обычный.
pub fn kda_color(ratio: f32) -> Color32 {
    if ratio >= 5.0 {
        theme::AMBER_TEXT
    } else if ratio >= 3.0 {
        theme::ACCENT_TEXT
    } else {
        theme::TEXT_MUTED
    }
}

/// Иконка чемпиона в квадрате `rect` (пока картинка грузится — серая заглушка).
pub fn champion_icon(ui: &egui::Ui, images: &ImageStore, champion_id: i32, rect: Rect, dim: bool) {
    let radius = (rect.width() / 5.0) as u8;
    match images.get(ImageKey::Champion(champion_id)) {
        Some(image) => {
            let image = if dim { image.tint(Color32::from_white_alpha(110)) } else { image };
            image.corner_radius(radius).paint_at(ui, rect);
        }
        None => {
            ui.painter().rect_filled(rect, radius, white(13));
        }
    }
}

/// Предметы в ряд: 6 слотов, ячейка роли (если в ней что-то есть) и тринкет — см.
/// [`PlayerStats::all_items`]. Пустой слот — тёмный квадрат.
pub fn item_row(ui: &mut egui::Ui, images: &ImageStore, items: &[i32], size: f32) {
    const GAP: f32 = 2.0;
    let count = items.len().max(7);
    let width = count as f32 * size + (count - 1) as f32 * GAP;
    let (strip, _) = ui.allocate_exact_size(vec2(width, size), Sense::hover());
    for index in 0..count {
        let rect = Rect::from_min_size(pos2(strip.left() + index as f32 * (size + GAP), strip.top()), Vec2::splat(size));
        let item = items.get(index).copied().unwrap_or(0);
        match (item > 0).then(|| images.get(ImageKey::Item(item))).flatten() {
            Some(image) => image.corner_radius(3).paint_at(ui, rect),
            None => {
                ui.painter().rect_filled(rect, 3, white(8));
            }
        }
        ui.painter().rect_stroke(rect, 3, Stroke::new(1.0, white(18)), StrokeKind::Inside);
    }
}

// ----- Окно «Подробности игры» --------------------------------------------------

/// Открытое окно подробностей.
pub struct MatchDialog {
    pub account: AccountId,
    /// Чья это игра (для заголовка).
    pub owner: RiotId,
    /// Краткие данные — заголовок виден сразу, пока грузятся подробности.
    pub summary: MatchSummary,
    /// `None` — ещё грузится.
    pub details: Option<Result<MatchDetails, AppError>>,
}

/// Что сделать после кадра.
pub enum DialogAction {
    None,
    Close,
    /// Повторить загрузку после ошибки.
    Retry,
}

/// Нынешние ранги игроков для окна (их загружают отдельно от самой игры).
#[derive(Clone, Copy)]
pub struct Ranks<'a> {
    /// Кого уже нашли. `'a` — время жизни: структура лишь ссылается на таблицу,
    /// которой владеет приложение, и не может её пережить.
    pub known: &'a HashMap<RiotId, RankedQueues>,
    /// Запрос ещё идёт — у остальных показываем «…».
    pub loading: bool,
}

/// Очередь «Флекс 5×5» — в такой игре показываем ранг во флексе.
const QUEUE_FLEX: i32 = 440;

/// Какой ранг показать: в нужной очереди, а если его там нет — в другой, с пометкой.
pub fn pick_rank(queues: &RankedQueues, prefer_flex: bool) -> Option<(&RankedStats, Option<&'static str>)> {
    let (first, second, note) = if prefer_flex {
        (&queues.flex, &queues.solo, "соло")
    } else {
        (&queues.solo, &queues.flex, "флекс")
    };
    match (first, second) {
        (Some(stats), _) => Some((stats, None)),
        (None, Some(stats)) => Some((stats, Some(note))),
        (None, None) => None,
    }
}

/// Ширина окна: не шире этого и не шире окна приложения (минимум — 940 px).
const DIALOG_WIDTH: f32 = 860.0;
/// Левая колонка шапки: иконка, результат, режим, предметы.
const HERO_LEFT: f32 = 220.0;
/// Высота строки игрока в списках команд.
const ROW_HEIGHT: f32 = 40.0;
/// Полоски урона: своя команда — синие, соперники — оранжево-красные.
const TEAM_BLUE: Color32 = Color32::from_rgb(0x5B, 0x9B, 0xE6);
const TEAM_RED: Color32 = Color32::from_rgb(0xE5, 0x73, 0x4B);

/// Цифры «моей игры» для шапки и меток. Без подробностей (ещё грузятся) — только то,
/// что есть в краткой записи игры.
#[derive(Debug, Clone, PartialEq)]
pub struct MyGame {
    /// Старая запись Арены: кто был в команде, неизвестно, — долей команды нет.
    pub team_unknown: bool,
    /// Участие в убийствах команды, %, и (мои убийства + помощь, убийства команды).
    pub kill_share: Option<(f32, u32, u32)>,
    /// Доля урона и золота команды, %.
    pub damage_share: Option<f32>,
    pub gold_share: Option<f32>,
    /// Лучший KDA среди всех 10 игроков.
    pub best_kda: bool,
    /// Особые моменты: «Больше всех урона в игре», «Тройное убийство»…
    pub highlights: Vec<String>,
}

impl MyGame {
    pub fn new(me: &PlayerStats, details: Option<&MatchDetails>) -> Self {
        let mut game = Self {
            team_unknown: false,
            kill_share: None,
            damage_share: None,
            gold_share: None,
            best_kda: false,
            highlights: Vec::new(),
        };
        let Some(details) = details else {
            game.highlights.extend(me.multikill_label().map(str::to_string));
            return game;
        };
        let everyone: Vec<&PlayerLine> = details.teams.iter().flat_map(|t| &t.players).collect();
        let Some(mine) = details.teams.iter().find(|t| t.is_mine()) else {
            return game;
        };
        game.team_unknown = !details.teams_known();
        if !game.team_unknown {
            let team_kills = mine.kills();
            let team_damage: u32 = mine.players.iter().map(|p| p.stats.damage).sum();
            let team_gold: u32 = mine.players.iter().map(|p| p.stats.gold).sum();
            let percent = |part: u32, whole: u32| (whole > 0).then_some(part as f32 * 100.0 / whole as f32);
            game.kill_share = percent(me.kills + me.assists, team_kills).map(|p| (p, me.kills + me.assists, team_kills));
            game.damage_share = percent(me.damage, team_damage);
            game.gold_share = percent(me.gold, team_gold);
        }
        game.best_kda = everyone.iter().all(|p| p.is_me || p.stats.kda_ratio() <= me.kda_ratio());

        if me.damage > 0 && everyone.iter().all(|p| p.is_me || p.stats.damage < me.damage) {
            game.highlights.push("Больше всех урона в игре".into());
        }
        game.highlights.extend(me.multikill_label().map(str::to_string));
        if !game.team_unknown
            && mine.players.len() > 1
            && mine.players.iter().all(|p| p.is_me || p.stats.deaths > me.deaths)
        {
            game.highlights.push("Меньше всех смертей в команде".into());
        }
        // Оппонент по линии — соперник на той же позиции.
        let opponent = (!me.position.is_empty())
            .then(|| {
                details
                    .teams
                    .iter()
                    .filter(|t| !t.is_mine())
                    .flat_map(|t| &t.players)
                    .find(|p| p.stats.position == me.position)
            })
            .flatten();
        if let Some(opponent) = opponent {
            let diff = me.gold as i64 - opponent.stats.gold as i64;
            if diff.abs() >= 500 {
                let sign = if diff > 0 { '+' } else { '−' };
                game.highlights.push(format!("{sign}{:.1}k золота против оппонента по линии", diff.abs() as f32 / 1000.0));
            }
        }
        game
    }
}

/// «мид», «лес»… по позиции из записи игры; пусто — неизвестна.
fn position_label(position: &str) -> Option<String> {
    crate::lobby::Position::from_lcu(position).map(|p| p.label().to_lowercase())
}

impl MatchDialog {
    pub fn show(&self, ctx: &egui::Context, images: &ImageStore, ranks: Ranks<'_>) -> DialogAction {
        let mut action = DialogAction::None;
        let screen = ctx.content_rect();
        // Окно приложения бывает и 940×540: окно игры по ширине подстраивается под него,
        // а метки и команды прокручиваются в том, что осталось под шапкой.
        let width = DIALOG_WIDTH.min(screen.width() - 60.0).max(600.0);
        let modal = egui::Modal::new(egui::Id::unique("match_details"))
            .frame(theme::dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(width);
                let details = self.details.as_ref().and_then(|d| d.as_ref().ok());
                let me = details
                    .and_then(|d| d.teams.iter().flat_map(|t| &t.players).find(|p| p.is_me))
                    .map_or(&self.summary.me, |p| &p.stats);
                let game = MyGame::new(me, details);
                if self.hero(ui, images, me, &game) {
                    action = DialogAction::Close;
                }
                ui.add_space(12.0);
                match &self.details {
                    None => {
                        ui.horizontal(|ui| {
                            widgets::spinner(ui, 16.0);
                            ui.label(RichText::new("Загружаю подробности игры…").size(12.5).color(theme::TEXT_MUTED));
                        });
                        ui.add_space(8.0);
                    }
                    Some(Err(error)) => {
                        ui.horizontal(|ui| {
                            let (rect, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                            widgets::paint_icon(ui.painter(), rect, Icon::Warning, theme::RED_TEXT);
                            ui.add(egui::Label::new(RichText::new(error.to_string()).size(12.5).color(theme::RED_TEXT)).wrap());
                        });
                        ui.add_space(10.0);
                        if ui.add(widgets::Button::outline("Повторить").icon(Icon::Refresh)).clicked() {
                            action = DialogAction::Retry;
                        }
                    }
                    Some(Ok(details)) => {
                        // Высоту задаём явно: иначе область прокрутки берёт место, которое
                        // осталось в окне с прошлого кадра (пока шла загрузка, окно было
                        // маленьким) — и остаётся полоской. `min_scrolled_height` заставляет
                        // её вырасти до `height`, `auto_shrink` — не больше содержимого.
                        let height = (screen.height() - 300.0).max(140.0);
                        egui::ScrollArea::vertical()
                            .max_height(height)
                            .min_scrolled_height(height)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                highlights(ui, &game.highlights);
                                teams(ui, details, images, ranks);
                            });
                    }
                }
            });
        if modal.should_close() {
            action = DialogAction::Close;
        }
        action
    }

    /// Шапка: слева иконка, «Победа», чемпион и позиция, режим и время, предметы;
    /// справа шесть плиток с цифрами. Сверху вниз — лёгкая подсветка цветом результата.
    /// Возвращает true, если нажали «закрыть».
    fn hero(&self, ui: &mut egui::Ui, images: &ImageStore, me: &PlayerStats, game: &MyGame) -> bool {
        let summary = &self.summary;
        let mut close = false;
        // Подсветку рисуем под содержимым: место под неё занимаем заранее, а саму
        // фигуру подставляем, когда известна высота шапки.
        let background = ui.painter().add(egui::Shape::Noop);
        let top = ui.cursor().min;
        let response = ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            ui.vertical(|ui| {
                ui.set_width(HERO_LEFT);
                ui.spacing_mut().item_spacing.y = 8.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    let (icon, _) = ui.allocate_exact_size(vec2(60.0, 60.0), Sense::hover());
                    champion_icon(ui, images, me.champion_id, icon, summary.remake);
                    ui.painter().rect_stroke(icon, 12, Stroke::new(2.0, result_color(summary.win, summary.remake)), StrokeKind::Outside);
                    if me.champ_level > 0 {
                        let galley = widgets::text_galley(ui, RichText::new(me.champ_level.to_string()).size(9.5).semibold());
                        let badge = Rect::from_min_size(
                            pos2(icon.right() - galley.size().x - 2.0, icon.bottom() - 10.0),
                            vec2(galley.size().x + 6.0, 13.0),
                        );
                        ui.painter().rect_filled(badge, 3, theme::BADGE_BG);
                        ui.painter().galley(badge.center() - galley.size() / 2.0, galley, theme::TEXT);
                    }
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let (result, color) = result_label(summary.win, summary.remake);
                        ui.label(RichText::new(result).size(21.0).strong().color(color));
                        let mut title = champion_name(me);
                        if let Some(position) = position_label(&me.position) {
                            title.push_str(&format!(" · {position}"));
                        }
                        ui.add(egui::Label::new(RichText::new(title).size(14.5).semibold().color(theme::TEXT)).truncate());
                    });
                });
                ui.label(
                    RichText::new(format!(
                        "{} · {}\n{} · {}",
                        summary.queue_label(),
                        duration(summary.duration_secs),
                        format::relative_time(summary.played_at),
                        self.owner
                    ))
                    .size(12.0)
                    .color(theme::TEXT_MUTED),
                );
                let items = me.all_items();
                // Восемь клеток по 26 px в колонку уже не входят.
                item_row(ui, images, &items, if items.len() > 7 { 25.0 } else { 26.0 });
            });
            let tiles_width = ui.available_width() - 44.0;
            ui.vertical(|ui| {
                ui.set_width(tiles_width);
                stat_tiles(ui, me, game, summary.duration_secs, tiles_width);
            });
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                close = ui.add(IconButton::new(Icon::Close)).on_hover_text("Закрыть (Esc)").clicked();
            });
        });
        // Подсветка: от цвета результата сверху к прозрачному внизу, во всю ширину окна.
        let rect = Rect::from_min_max(
            pos2(response.response.rect.left() - 20.0, top.y - 20.0),
            pos2(response.response.rect.right() + 20.0, response.response.rect.bottom() + 12.0),
        );
        let color = result_color(summary.win, summary.remake);
        let mut mesh = egui::Mesh::default();
        mesh.colored_vertex(rect.left_top(), alpha(color, 30));
        mesh.colored_vertex(rect.right_top(), alpha(color, 30));
        mesh.colored_vertex(rect.left_bottom(), alpha(color, 0));
        mesh.colored_vertex(rect.right_bottom(), alpha(color, 0));
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(1, 3, 2);
        ui.painter().set(background, egui::Shape::mesh(mesh));
        close
    }
}

/// Шесть плиток 3×2: K/D/A, участие в убийствах, доля урона, CS, золото, обзор.
fn stat_tiles(ui: &mut egui::Ui, me: &PlayerStats, game: &MyGame, duration_secs: u32, width: f32) {
    const GAP: f32 = 10.0;
    let minutes = duration_secs.max(60) as f32 / 60.0;
    let unknown = || {
        let why = if game.team_unknown { "команда неизвестна" } else { "…" };
        ("—".to_string(), why.to_string())
    };
    let (kill_value, kill_sub) = game
        .kill_share
        .map_or_else(unknown, |(p, mine, team)| (format!("{p:.0}%"), format!("{mine} из {team} убийств команды")));
    let damage_value = game.damage_share.map_or("—".to_string(), |p| format!("{p:.0}%"));
    let gold_sub = game.gold_share.map_or_else(|| "золото".to_string(), |p| format!("{p:.0}% золота команды"));
    let mut kda_sub = format!("KDA {:.2}", me.kda_ratio());
    if game.best_kda {
        kda_sub.push_str(" — лучший в игре");
    }
    let tiles: [(&str, String, Color32, String); 6] = [
        ("K / D / A", format!("{} / {} / {}", me.kills, me.deaths, me.assists), theme::TEXT, kda_sub),
        ("Участие в убийствах", kill_value, theme::GREEN_TEXT, kill_sub),
        ("Доля урона", damage_value, theme::ACCENT_TEXT, format!("{} урона чемпионам", number(me.damage))),
        ("CS", me.cs.to_string(), theme::TEXT, format!("{:.1} в минуту", me.cs as f32 / minutes)),
        ("Золото", number(me.gold), theme::AMBER_TEXT, gold_sub),
        ("Обзор", me.vision.to_string(), theme::TEXT, format!("{:.1} в минуту", me.vision as f32 / minutes)),
    ];
    let tile_width = (width - GAP * 2.0) / 3.0;
    for row in tiles.chunks(3) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            for (title, value, color, sub) in row {
                // Поля по бокам — 10: при 12 длинные подписи («KDA 22.00 — лучший в игре»)
                // обрезались.
                egui::Frame::new()
                    .fill(white(6))
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .corner_radius(6)
                    .inner_margin(Margin::symmetric(10, 9))
                    .show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.set_width(tile_width - 20.0);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(theme::caps(title));
                            ui.add(egui::Label::new(RichText::new(value).size(19.0).strong().color(*color)).truncate());
                            ui.add(egui::Label::new(RichText::new(sub).size(11.0).color(theme::TEXT_MUTED)).truncate());
                        });
                    });
            }
        });
        ui.add_space(GAP - ui.spacing().item_spacing.y);
    }
}

/// Метки особых моментов игры в ряд.
fn highlights(ui: &mut egui::Ui, highlights: &[String]) {
    if highlights.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        for text in highlights {
            // Урон — золотая, серия убийств — оранжевая, отставание — серая, остальное — зелёная.
            let tone = if text.starts_with("Больше всех") {
                Tone::Accent
            } else if text.contains("убийство") || text == "Пентакилл" {
                Tone::Amber
            } else if text.starts_with('−') {
                Tone::Neutral
            } else {
                Tone::Green
            };
            widgets::pill(ui, text, tone);
        }
    });
    ui.add_space(12.0);
}

/// Обе команды рядом: своя слева. В Арене команд больше двух — все чужие в колонке справа.
fn teams(ui: &mut egui::Ui, details: &MatchDetails, images: &ImageStore, ranks: Ranks<'_>) {
    const GAP: f32 = 18.0;
    let max_damage = details.teams.iter().flat_map(|t| &t.players).map(|p| p.stats.damage).max().unwrap_or(0).max(1);
    let column = (ui.available_width() - GAP) / 2.0;
    let (left, right) = details.teams.split_at(details.teams.len().min(1));
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        for list in [left, right] {
            ui.vertical(|ui| {
                ui.set_width(column);
                team_list(ui, list, details, max_damage, images, ranks, column);
            });
        }
    });
}

/// «ваша команда · победа», под ней счёт («36 уб. · башни 9…») и пять строк игроков.
/// `teams` — обычно одна команда; в колонке соперников Арены — все остальные.
fn team_list(
    ui: &mut egui::Ui,
    teams: &[TeamDetails],
    details: &MatchDetails,
    max_damage: u32,
    images: &ImageStore,
    ranks: Ranks<'_>,
    width: f32,
) {
    const TEAM_GAP: f32 = 8.0;
    let Some(team) = teams.first() else {
        return;
    };
    let who = match (details.teams_known(), team.is_mine()) {
        (true, true) => "Ваша команда",
        (true, false) => "Соперники",
        // Старая запись Арены: вместо команд — половины итоговой таблицы.
        (false, _) if team.win => "Верхняя половина",
        (false, _) => "Нижняя половина",
    };
    let (result, color) = if details.remake {
        ("ремейк", theme::TEXT_MUTED)
    } else if team.win {
        ("победа", theme::GREEN_TEXT)
    } else {
        ("поражение", theme::RED_TEXT)
    };
    // У нескольких команд сразу общего исхода и счёта нет.
    let several = teams.len() > 1;
    let (title, color) = if several {
        (who.to_string(), theme::TEXT_MUTED)
    } else {
        (format!("{who} · {result}"), color)
    };
    let score = if several {
        format!("команд: {} · лучшие места сверху", teams.len())
    } else if !details.teams_known() {
        format!("{} уб. · кто с кем играл, не записано", team.kills())
    } else if is_arena(details.queue_id) {
        format!("{} уб.", team.kills())
    } else {
        format!("{} уб. · башни {} · драконы {} · бароны {}", team.kills(), team.towers, team.dragons, team.barons)
    };
    // Счёт — второй строкой: в одну с «поражение» он не помещался, и надписи слипались.
    ui.spacing_mut().item_spacing.y = 2.0;
    ui.label(theme::caps(&title).color(color));
    ui.label(RichText::new(score).size(11.0).color(theme::TEXT_MUTED));
    ui.add_space(4.0);
    ui.spacing_mut().item_spacing.y = 4.0;
    for (index, team) in teams.iter().enumerate() {
        if index > 0 {
            ui.add_space(TEAM_GAP);
        }
        let ruin = ruin::find(team, details);
        for (index, player) in team.players.iter().enumerate() {
            let ruin = ruin.as_ref().filter(|r| r.player == index);
            player_row(ui, player, team, details, ruin, max_damage, images, ranks, width);
        }
    }
}

/// Строка игрока: иконка, ник, чемпион и ранг, K/D/A, урон с полоской.
/// При наведении — остальное: золото, CS, обзор, предметы.
/// `ruin` — сыграл хуже всех: метка «руина?» (а в победившей команде «протащили») после
/// ника, а причины — в подсказке. `None` — обычный игрок.
#[allow(clippy::too_many_arguments)]
fn player_row(
    ui: &mut egui::Ui,
    player: &PlayerLine,
    team: &TeamDetails,
    details: &MatchDetails,
    ruin: Option<&Ruin>,
    max_damage: u32,
    images: &ImageStore,
    ranks: Ranks<'_>,
    width: f32,
) {
    const KDA: f32 = 64.0;
    const DAMAGE: f32 = 96.0;
    const MARK_GAP: f32 = 7.0;
    let stats = &player.stats;
    let (rect, response) = ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::hover());
    let painter = ui.painter_at(rect.expand(2.0));
    if player.is_me {
        painter.rect_filled(rect, theme::RADIUS, alpha(theme::ACCENT, 28));
        painter.rect_stroke(rect, theme::RADIUS, Stroke::new(1.0, alpha(theme::ACCENT_LIGHT, 80)), StrokeKind::Inside);
    } else {
        painter.rect_filled(rect, theme::RADIUS, if response.hovered() { white(10) } else { white(5) });
    }

    // Иконка чемпиона.
    let icon = Rect::from_min_size(pos2(rect.left() + 8.0, rect.center().y - 14.0), Vec2::splat(28.0));
    champion_icon(ui, images, stats.champion_id, icon, false);

    // Ник и «чемпион · ранг».
    let text_left = icon.right() + 10.0;
    let text_right = rect.right() - 8.0 - DAMAGE - 10.0 - KDA - 10.0;
    let name_rect = Rect::from_x_y_ranges(text_left..=text_right, rect.top() + 4.0..=rect.bottom() - 4.0);
    let mut name_ui = ui.new_child(egui::UiBuilder::new().max_rect(name_rect).layout(Layout::top_down(Align::Min)));
    name_ui.spacing_mut().item_spacing.y = 1.0;
    let name = match &player.riot_id {
        Some(id) => RichText::new(&id.game_name).color(theme::TEXT),
        None => RichText::new("Скрытый игрок").italics().color(theme::TEXT_MUTED),
    };
    let name = if player.is_me { name.strong() } else { name };
    // Метка — сразу за ником. Длинный ник обрезаем с запасом на метку, чтобы она осталась.
    let (mark, mark_title, mark_color) = match ruin {
        Some(Ruin { won: true, .. }) => ("протащили", "Команда победила, несмотря на его игру", theme::AMBER_TEXT),
        _ => ("руина?", "Вероятно, тролль — руина", theme::RED_TEXT),
    };
    let mark = ruin.map(|_| widgets::text_galley(ui, RichText::new(mark).size(12.5)));
    let mark_width = mark.as_ref().map_or(0.0, |mark| mark.size().x + MARK_GAP);
    let name = name_ui
        .scope(|ui| {
            ui.set_max_width(name_rect.width() - mark_width);
            ui.add(egui::Label::new(name.size(12.5)).truncate()).rect
        })
        .inner;
    if let Some(mark) = mark {
        painter.galley(name.right_top() + vec2(MARK_GAP, 0.0), mark, mark_color);
    }
    let mut line = vec![(champion_name(stats), theme::TEXT_MUTED)];
    let queues = player.riot_id.as_ref().and_then(|id| ranks.known.get(id));
    match queues.map(|q| pick_rank(q, details.queue_id == QUEUE_FLEX)) {
        Some(Some((rank, _))) => line.push((rank.rank_label(), theme::tier_color(Some(rank.tier)))),
        Some(None) => line.push(("без ранга".into(), theme::TEXT_HINT)),
        None if ranks.loading && player.riot_id.is_some() => line.push(("…".into(), theme::TEXT_HINT)),
        None => {}
    }
    let mut job = egui::text::LayoutJob::default();
    for (index, (text, color)) in line.iter().enumerate() {
        if index > 0 {
            job.append(" · ", 0.0, egui::TextFormat::simple(egui::FontId::proportional(11.0), theme::TEXT_HINT));
        }
        job.append(text, 0.0, egui::TextFormat::simple(egui::FontId::proportional(11.0), *color));
    }
    name_ui.add(egui::Label::new(job).truncate());

    // K/D/A справа от ника.
    let kda_rect = Rect::from_x_y_ranges(text_right + 10.0..=text_right + 10.0 + KDA, rect.y_range());
    painter.text(
        pos2(kda_rect.right(), rect.center().y),
        egui::Align2::RIGHT_CENTER,
        stats.kda(),
        egui::FontId::proportional(12.5),
        theme::TEXT,
    );

    // Урон: число и полоска относительно лучшего урона в игре.
    let damage_rect = Rect::from_x_y_ranges(rect.right() - 8.0 - DAMAGE..=rect.right() - 8.0, rect.y_range());
    painter.text(
        pos2(damage_rect.right(), rect.center().y - 7.0),
        egui::Align2::RIGHT_CENTER,
        number(stats.damage),
        egui::FontId::proportional(11.5),
        theme::TEXT_MUTED,
    );
    let bar = Rect::from_min_size(pos2(damage_rect.left(), rect.center().y + 6.0), vec2(damage_rect.width(), 4.0));
    painter.rect_filled(bar, 2, white(14));
    let share = stats.damage as f32 / max_damage as f32;
    let team_known = details.teams_known();
    let color = if player.is_me {
        theme::ACCENT_LIGHT
    } else if team_known && team.is_mine() {
        TEAM_BLUE
    } else {
        TEAM_RED
    };
    painter.rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * share, bar.height())), 2, color);

    let team_kills = team.kills();
    response.on_hover_ui(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        if let Some(ruin) = ruin {
            ui.label(RichText::new(mark_title).size(12.0).semibold().color(mark_color));
            for reason in &ruin.reasons {
                ui.label(RichText::new(reason).size(12.0).color(theme::TEXT));
            }
            ui.separator();
        }
        let mut kda = format!("KDA {:.2}", stats.kda_ratio());
        if let Some(kp) = player.kill_participation(team_kills).filter(|_| team_known) {
            kda.push_str(&format!(" · участие {kp:.0}%"));
        }
        ui.label(RichText::new(kda).size(12.0).color(kda_color(stats.kda_ratio())));
        ui.label(
            RichText::new(format!(
                "Золото {} · CS {} ({:.1}/мин) · обзор {}",
                number(stats.gold),
                stats.cs,
                stats.cs_per_minute(details.duration_secs),
                stats.vision
            ))
            .size(12.0)
            .color(theme::TEXT),
        );
        if let Some(label) = stats.multikill_label() {
            ui.label(RichText::new(label).size(12.0).color(theme::AMBER_TEXT));
        }
        item_row(ui, images, &stats.all_items(), 22.0);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riot::models::MATCH_STATS_VERSION;

    fn stats(champion_id: i32) -> PlayerStats {
        PlayerStats {
            champion_id,
            champ_level: 16,
            kills: 5,
            deaths: 3,
            assists: 7,
            cs: 180,
            gold: 11_000,
            damage: 20_000,
            items: vec![3031, 0, 0, 0, 0, 0, 3340],
            ..Default::default()
        }
    }

    fn details() -> MatchDetails {
        let team = |win: bool, first: i32| TeamDetails {
            win,
            towers: 5,
            dragons: 2,
            barons: 1,
            players: (0..5)
                .map(|i| PlayerLine {
                    riot_id: RiotId::parse(&format!("Игрок{}#RU1", first + i)).ok(),
                    is_me: first + i == 1,
                    stats: stats(first + i),
                })
                .collect(),
        };
        MatchDetails {
            id: "RU_1".into(),
            queue_id: 420,
            played_at: 0,
            duration_secs: 2005,
            remake: false,
            version: 0,
            teams: vec![team(true, 1), team(false, 6)],
        }
    }

    #[test]
    fn rank_is_taken_from_the_game_queue_first() {
        use crate::riot::{Division, Tier};
        let rank = |tier, lp| RankedStats { tier, division: Division::Two, lp, wins: 10, losses: None };
        let both = RankedQueues { solo: Some(rank(Tier::Gold, 40)), flex: Some(rank(Tier::Silver, 10)) };
        // Обычная игра — соло-ранг; игра во флексе — флекс-ранг. Пометки нет.
        assert_eq!(pick_rank(&both, false).map(|(r, note)| (r.tier, note)), Some((Tier::Gold, None)));
        assert_eq!(pick_rank(&both, true).map(|(r, note)| (r.tier, note)), Some((Tier::Silver, None)));
        // Нужного ранга нет — берём другой и подписываем, откуда он.
        let flex_only = RankedQueues { solo: None, flex: Some(rank(Tier::Silver, 10)) };
        assert_eq!(pick_rank(&flex_only, false).map(|(r, note)| (r.tier, note)), Some((Tier::Silver, Some("флекс"))));
        let solo_only = RankedQueues { solo: Some(rank(Tier::Gold, 40)), flex: None };
        assert_eq!(pick_rank(&solo_only, true).map(|(r, note)| (r.tier, note)), Some((Tier::Gold, Some("соло"))));
        assert!(pick_rank(&RankedQueues::default(), false).is_none());
    }

    fn dialog() -> MatchDialog {
        MatchDialog {
            account: 1,
            owner: RiotId::parse("Игрок1#RU1").unwrap(),
            summary: MatchSummary {
                id: "RU_1".into(),
                win: true,
                remake: false,
                queue_id: 420,
                played_at: 0,
                duration_secs: 2005,
                stats_version: MATCH_STATS_VERSION,
                me: stats(1),
            },
            details: None,
        }
    }

    /// Окно сначала маленькое («загружаю…»), потом приходят подробности — оно должно
    /// вырасти и показать игроков, а не остаться полоской (так было в окне ~1160×530),
    /// и целиком помещаться в окно приложения, в том числе самого малого размера (940×540).
    #[test]
    fn dialog_grows_when_details_arrive_and_fits_the_window() {
        for screen in [vec2(1160.0, 530.0), vec2(940.0, 540.0), vec2(1400.0, 900.0)] {
            let ctx = egui::Context::default();
            let images = ImageStore::default();
            let mut dialog = dialog();
            let frame = |dialog: &MatchDialog| {
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), screen)),
                    ..Default::default()
                };
                ctx.run_ui(input, |ui| {
                    let known = HashMap::new();
                    dialog.show(ui.ctx(), &images, Ranks { known: &known, loading: true });
                })
                .drop_without_applying_deltas();
            };
            for _ in 0..3 {
                frame(&dialog);
            }
            dialog.details = Some(Ok(details()));
            for _ in 0..5 {
                frame(&dialog);
            }
            let rect = ctx
                .memory(|m| m.area_rect(egui::Id::unique("match_details")))
                .expect("окно подробностей показано");
            assert!(rect.height() > 400.0, "{screen:?}: окно подробностей сжалось: {rect:?}");
            assert!(rect.top() >= -1.0 && rect.bottom() <= screen.y + 1.0, "{screen:?}: вылезает по высоте: {rect:?}");
            assert!(rect.left() >= -1.0 && rect.right() <= screen.x + 1.0, "{screen:?}: вылезает по ширине: {rect:?}");
        }
    }

    /// Надпись окна: где она на экране и не обрезана ли многоточием.
    struct Shown {
        text: String,
        rect: Rect,
        cut: bool,
    }

    /// Показывает окно 1100×720 полторы секунды и возвращает надписи последнего кадра.
    /// `events` — что случилось в начале; `time` идёт дальше от вызова к вызову.
    fn watch(ctx: &egui::Context, dialog: &MatchDialog, time: &mut f64, mut events: Vec<egui::Event>) -> Vec<Shown> {
        fn collect(shape: &egui::Shape, shown: &mut Vec<Shown>) {
            match shape {
                egui::Shape::Text(text) => shown.push(Shown {
                    text: text.galley.text().to_string(),
                    rect: text.visual_bounding_rect(),
                    cut: text.galley.elided,
                }),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, shown)),
                _ => {}
            }
        }
        let (images, known) = (ImageStore::default(), HashMap::new());
        let mut shown = Vec::new();
        for _ in 0..5 {
            *time += 0.3;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1100.0, 720.0))),
                time: Some(*time),
                events: std::mem::take(&mut events),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                dialog.show(ui.ctx(), &images, Ranks { known: &known, loading: false });
            });
            shown.clear();
            output.shapes.iter().for_each(|clipped| collect(&clipped.shape, &mut shown));
            output.drop_without_applying_deltas();
        }
        shown
    }

    /// Надписи не обрезаны и не налезают друг на друга — даже при поражении (слово длиннее
    /// «победы») и самых длинных числах.
    #[test]
    fn texts_are_whole_and_do_not_touch() {
        let mut details = details();
        for team in &mut details.teams {
            team.win = !team.win; // своя команда проиграла
            (team.towers, team.dragons, team.barons) = (11, 5, 3);
            for player in &mut team.players {
                (player.stats.kills, player.stats.deaths, player.stats.assists) = (21, 10, 25);
            }
        }
        let me = &mut details.teams[0].players[0].stats;
        (me.kills, me.deaths, me.assists, me.damage) = (25, 1, 30, 104_200);
        let mut dialog = dialog();
        dialog.summary.win = false;
        dialog.details = Some(Ok(details));

        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let shown = watch(&ctx, &dialog, &mut 0.0, Vec::new());
        for text in [
            "ваша команда · поражение",
            "109 уб. · башни 11 · драконы 5 · бароны 3",
            "KDA 55.00 — лучший в игре",
            "55 из 109 убийств команды",
            "104 200 урона чемпионам",
        ] {
            assert!(shown.iter().any(|s| s.text == text), "нет надписи «{text}»");
        }
        for (i, a) in shown.iter().enumerate() {
            assert!(!a.cut, "«{}» не помещается", a.text);
            for b in &shown[i + 1..] {
                assert!(!a.rect.intersects(b.rect), "«{}» налезает на «{}»", a.text, b.text);
            }
        }
    }

    /// Метка стоит сразу за ником и не задевает K/D/A, даже если ник не помещается,
    /// а причины видны только при наведении на строку. У остальных игроков метки нет.
    #[test]
    fn ruin_mark_follows_the_name_and_hover_explains_it() {
        // Третий из проигравших соперников и третий из победивших своих.
        check_mark(1, "руина?", "Вероятно, тролль — руина");
        check_mark(0, "протащили", "Команда победила, несмотря на его игру");
    }

    fn check_mark(team: usize, label: &str, title: &str) {
        const REASON: &str = "12 смертей — больше всех в игре, у остальных в среднем 3.0";
        let long_name = "Ш".repeat(40);
        let mut details = details();
        // Он сыграл 1/12/2, остальные по 5/3/7.
        let ruined = &mut details.teams[team].players[2];
        ruined.riot_id = Some(RiotId { game_name: long_name.clone(), tag_line: "RU1".into() });
        (ruined.stats.kills, ruined.stats.deaths, ruined.stats.assists) = (1, 12, 2);
        let mut dialog = dialog();
        dialog.details = Some(Ok(details));

        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut time = 0.0;
        let place = |shown: &[Shown], text: &str| {
            let found: Vec<Rect> = shown.iter().filter(|s| s.text == text).map(|s| s.rect).collect();
            assert_eq!(found.len(), 1, "«{text}» — ровно один раз");
            found[0]
        };
        let shown = watch(&ctx, &dialog, &mut time, Vec::new());
        let (name, mark, kda) = (place(&shown, &long_name), place(&shown, label), place(&shown, "1/12/2"));
        assert!(name.right() <= mark.left() && mark.right() <= kda.left(), "ник {name:?}, метка {mark:?}, K/D/A {kda:?}");
        assert!(mark.y_range().contains(name.center().y), "метка на строке ника: {name:?}, {mark:?}");
        assert!(!shown.iter().any(|s| s.text == title), "без наведения причин не видно");

        // Мышь встала на метку — через полсекунды появится подсказка.
        let shown = watch(&ctx, &dialog, &mut time, vec![egui::Event::PointerMoved(mark.center())]);
        place(&shown, title);
        place(&shown, REASON);
    }

    /// Цифры шапки и метки считаются по своей команде; пока подробностей нет — только
    /// то, что есть в краткой записи.
    #[test]
    fn my_game_numbers_and_highlights() {
        let mut details = details();
        // Игрок1 (это «я»): больше всех урона, тройное убийство, меньше всех смертей.
        let me = &mut details.teams[0].players[0].stats;
        me.damage = 30_000;
        me.deaths = 1;
        me.largest_multi_kill = 3;
        me.position = "middle".into();
        me.gold = 14_000;
        details.teams[1].players[2].stats.position = "middle".into();
        let me = details.teams[0].players[0].stats.clone();
        let game = MyGame::new(&me, Some(&details));
        // Убийства команды: 5 × 5 = 25; мои убийства + помощь = 12.
        let (kp, mine, team) = game.kill_share.unwrap();
        assert_eq!((mine, team), (12, 25));
        assert!((kp - 48.0).abs() < 0.01);
        // Урон команды: 30 000 + 4 × 20 000 = 110 000.
        assert!((game.damage_share.unwrap() - 27.27).abs() < 0.01);
        assert!(game.best_kda);
        assert_eq!(
            game.highlights,
            [
                "Больше всех урона в игре",
                "Тройное убийство",
                "Меньше всех смертей в команде",
                "+3.0k золота против оппонента по линии",
            ]
        );

        let loading = MyGame::new(&me, None);
        assert_eq!(loading.kill_share, None);
        assert_eq!(loading.highlights, ["Тройное убийство"]);
    }

    /// Игра Арены: команды по двое — (победа, номера игроков). Игрок1 — это «я».
    fn arena(teams: &[(bool, &[i32])]) -> MatchDetails {
        let team = |(win, players): &(bool, &[i32])| TeamDetails {
            win: *win,
            towers: 0,
            dragons: 0,
            barons: 0,
            players: players
                .iter()
                .map(|i| PlayerLine {
                    riot_id: RiotId::parse(&format!("Игрок{i}#RU1")).ok(),
                    is_me: *i == 1,
                    stats: stats(*i),
                })
                .collect(),
        };
        MatchDetails { queue_id: 1700, teams: teams.iter().map(team).collect(), ..details() }
    }

    /// Тексты окна с этой игрой и место каждого.
    fn texts(details: MatchDetails) -> Vec<Shown> {
        let mut dialog = dialog();
        dialog.summary.queue_id = details.queue_id;
        dialog.details = Some(Ok(details));
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        watch(&ctx, &dialog, &mut 0.0, Vec::new())
    }

    /// Арена: слева — только своя маленькая команда, справа — все остальные, с просветом
    /// между командами.
    #[test]
    fn arena_shows_my_small_team_against_the_others() {
        let shown = texts(arena(&[(true, &[1, 2]), (true, &[3, 4]), (false, &[5, 6])]));
        let place = |text: &str| -> Rect {
            let found: Vec<Rect> = shown.iter().filter(|s| s.text == text).map(|s| s.rect).collect();
            assert_eq!(found.len(), 1, "«{text}» — ровно один раз");
            found[0]
        };
        let (mine, others) = (place("ваша команда · победа"), place("соперники"));
        assert!(mine.right() < others.left(), "своя команда слева: {mine:?}, {others:?}");
        place("команд: 2 · лучшие места сверху");
        assert!(!shown.iter().any(|s| s.text.contains("башни")), "башен в Арене нет");
        let left = |player: i32| place(&format!("Игрок{player}")).left();
        assert!(left(2) < others.left(), "напарник — в моей колонке");
        assert!([3, 4, 5, 6].iter().all(|i| left(*i) > others.left()), "остальные — справа");
        // Между командами просвет больше, чем между игроками одной команды.
        let top = |player: i32| place(&format!("Игрок{player}")).top();
        assert!(top(5) - top(4) > top(4) - top(3), "3–4 и 5–6 — разные команды");

        // Показатели — против своей маленькой команды: у двоих по 5 убийств.
        let details = arena(&[(true, &[1, 2]), (true, &[3, 4]), (false, &[5, 6])]);
        let game = MyGame::new(&stats(1), Some(&details));
        assert_eq!(game.kill_share.map(|(_, mine, team)| (mine, team)), Some((12, 10)));
        assert_eq!(game.damage_share, Some(50.0));
    }

    /// Старая запись Арены: половины таблицы — не команды, и долей «в команде» нет.
    #[test]
    fn old_arena_record_does_not_guess_the_team() {
        let halves = || arena(&[(false, &[1, 2, 3, 4]), (true, &[5, 6, 7, 8])]);
        let shown = texts(halves());
        let has = |text: &str| shown.iter().any(|s| s.text == text);
        assert!(has("нижняя половина · поражение") && has("верхняя половина · победа"));
        assert!(has("команда неизвестна"), "вместо участия в убийствах");
        assert!(!shown.iter().any(|s| s.text.starts_with("ваша команда") || s.text.starts_with("соперники")));

        let mut me = stats(1);
        me.deaths = 0;
        let game = MyGame::new(&me, Some(&halves()));
        assert_eq!((game.kill_share, game.damage_share, game.gold_share), (None, None, None));
        assert!(!game.highlights.iter().any(|h| h.contains("в команде")), "{:?}", game.highlights);
    }

    #[test]
    fn formats_numbers_and_durations() {
        assert_eq!(number(0), "0");
        assert_eq!(number(999), "999");
        assert_eq!(number(15_200), "15 200");
        assert_eq!(number(1_234_567), "1 234 567");
        assert_eq!(duration(1819), "30:19");
        assert_eq!(duration(67), "1:07");
        assert_eq!(result_label(true, true).0, "Ремейк");
        assert_eq!(result_label(false, false).0, "Поражение");
    }
}
