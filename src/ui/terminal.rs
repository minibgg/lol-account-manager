//! Экран «Аккаунты» в стиле терминала (вариант D4): таблица с курсором-строкой,
//! панель выбранного аккаунта, строка подсказок клавиш, командная строка и справка.
//!
//! Всё набрано моноширинным шрифтом. Таблица рисуется вручную (painter): так строка
//! под курсором целиком перекрашивается в янтарный, а колонки стоят ровно.
//! Сами действия выполняет окно (app.rs): здесь только рисуем и возвращаем, что нажали.

use std::collections::{HashMap, HashSet};

use eframe::egui::{
    self, Align, Color32, CursorIcon, FontId, Layout, Margin, Rect, RichText, Sense, Stroke,
    StrokeKind, TextFormat, Ui, pos2, text::LayoutJob, vec2,
};

use crate::ban::{self, Ban};
use crate::decay;
use crate::error::AppError;
use crate::history::{self, DAY};
use crate::lobby::{self, LiveGame};
use crate::riot::{MatchSummary, RankedStats};
use crate::storage::{Account, AccountId, CachedProfile, unix_now};
use crate::ui::command::{Invocation, Suggestion};
use crate::ui::format;
use crate::ui::keymap::{self, Action};
use crate::ui::match_view;
use crate::ui::rank_history::lp_color;
use crate::ui::theme::{self, Weight, alpha, white};

/// Размер шрифта таблицы и панели.
pub const FONT: f32 = 12.5;
/// Высота строки таблицы.
pub const ROW_HEIGHT: f32 = 26.0;
/// Ширины колонок: курсор, аккаунт, регион, solo/duo, flex, 7 дней, игры. Остальное —
/// последняя колонка (в клиенте / обновляется / ошибка / теги).
const COLUMNS: [f32; 7] = [18.0, 238.0, 48.0, 168.0, 168.0, 58.0, 118.0];
const HEADERS: [&str; 8] = ["", "аккаунт", "рег", "solo/duo 5×5", "flex 5×5", "7д", "игры", ""];
/// Сколько клеток в полоске LP («████░░░»).
const BAR_CELLS: usize = 20;

fn font() -> FontId {
    theme::mono(FONT)
}

/// Строка из кусков разного цвета.
pub fn job(parts: &[(&str, Color32)], font: &FontId) -> LayoutJob {
    let mut job = LayoutJob::default();
    for (text, color) in parts {
        job.append(text, 0.0, TextFormat::simple(font.clone(), *color));
    }
    job
}

/// «платина II 35lp», «мастер 120lp».
pub fn rank_text(stats: &RankedStats) -> String {
    let tier = stats.tier.label_ru().to_lowercase();
    if stats.tier.is_apex() {
        format!("{tier} {}lp", stats.lp)
    } else {
        format!("{tier} {} {}lp", stats.division.roman(), stats.lp)
    }
}

/// Ранг очереди для ячейки: текст и цвет. `None` — данных ещё нет.
fn rank_cell(stats: Option<Option<&RankedStats>>) -> (String, Color32) {
    match stats {
        None => ("—".into(), theme::TEXT_HINT),
        Some(None) => ("без ранга".into(), theme::TEXT_HINT),
        Some(Some(s)) => (rank_text(s), theme::tier_color(Some(s.tier))),
    }
}

/// Пометка «↓5д» рядом с рангом: ранг скоро начнёт сгорать (или уже сгорает).
/// `None` — предупреждать не о чем.
fn decay_mark(account: &Account, queue: history::Queue, now: i64) -> Option<(String, Color32)> {
    let decay = decay::of_account(account, queue, now).filter(decay::Decay::is_warning)?;
    let color = if decay.is_urgent() { theme::RED_TEXT } else { theme::AMBER_TEXT };
    Some((format!(" {}", decay.short_label()), color))
}

/// Как изменился ранг за неделю: Solo/Duo, а если там тихо — Flex.
fn week_progress(account: &Account) -> Option<(history::Queue, history::Progress)> {
    let since = unix_now() - 7 * DAY;
    history::Queue::ALL
        .into_iter()
        .find_map(|queue| Some((queue, history::progress_since(&account.history, queue, since)?)))
}

/// «+62» / «−11» за неделю.
fn week_cell(account: &Account) -> (String, Color32) {
    match week_progress(account) {
        Some((_, p)) => (history::signed_lp(p.lp).trim_end_matches(" LP").to_string(), lp_color(p.lp)),
        None => ("·".into(), theme::TEXT_HINT),
    }
}

/// Цвет приглушённой строки: в забаненный аккаунт всё равно не зайти.
const BANNED_ROW: Color32 = Color32::from_rgb(0x5A, 0x61, 0x6C);
/// Плашка бана: фон и текст.
const BAN_BG: Color32 = Color32::from_rgb(0x3A, 0x1B, 0x1F);
const BAN_TEXT: Color32 = Color32::from_rgb(0xFF, 0x9A, 0x9C);

/// Плашка «бан 6д 4ч» у левого края ячейки. Возвращает, сколько места она заняла.
fn ban_badge(painter: &egui::Painter, left: egui::Pos2, text: String, is_cursor: bool) -> f32 {
    let galley = painter.layout_no_wrap(text, font(), BAN_TEXT);
    let size = vec2(galley.size().x + 12.0, 20.0);
    let rect = Rect::from_min_size(pos2(left.x, left.y - size.y / 2.0), size);
    // На янтарной курсор-строке красный фон терялся бы — там плашка почти чёрная.
    painter.rect_filled(rect, 2, if is_cursor { theme::ON_ACCENT } else { BAN_BG });
    painter.galley(rect.center() - galley.size() / 2.0, galley, BAN_TEXT);
    size.x + 10.0
}

/// Буква результата игры: W, L или · (игра не в счёт: ремейк, тренировка, своя игра).
pub fn game_letter(game: &MatchSummary) -> (&'static str, Color32) {
    if !game.counts() {
        ("·", theme::TEXT_HINT)
    } else if game.win {
        ("W", theme::GREEN_TEXT)
    } else {
        ("L", theme::RED_TEXT)
    }
}

/// Короткий текст ошибки для последней колонки.
fn short_error(error: &AppError) -> String {
    if error.is_offline() {
        "! нет связи".into()
    } else {
        format!("! {error}")
    }
}

/// До какого места прокрутить список строк, чтобы курсор был виден: ушёл выше видимой части — она
/// поднимается, ниже — опускается. Нужно спискам на `show_rows`: он рисует только видимые строки,
/// и к остальным сам прокрутить не может.
pub fn offset_to_cursor(cursor: usize, offset: f32, view_height: f32) -> f32 {
    let top = cursor as f32 * ROW_HEIGHT;
    offset.min(top).max(top + ROW_HEIGHT - view_height)
}

// ----- Таблица ------------------------------------------------------------------

/// Заголовок таблицы с отступами до первой строки.
const HEAD_HEIGHT: f32 = 32.0;
/// Меньше трёх строк таблица не показывает.
const MIN_ROWS: f32 = ROW_HEIGHT * 3.0;

/// Что нужно таблице, кроме самих аккаунтов.
pub struct Table<'a> {
    pub accounts: &'a [&'a Account],
    pub cursor: Option<AccountId>,
    pub in_client: Option<AccountId>,
    /// Отмеченные аккаунты (пробел) — для действий сразу с несколькими.
    pub marked: &'a HashSet<AccountId>,
    /// У кого сейчас идёт игра.
    pub live: &'a HashMap<AccountId, LiveGame>,
    pub refreshing: &'a HashSet<AccountId>,
    pub errors: &'a HashMap<AccountId, AppError>,
    /// Курсор сдвинули с клавиатуры — прокрутить к нему.
    pub scroll_to_cursor: bool,
    /// Сколько места ей можно занять вместе с заголовком. Меньше [`Table::MIN_HEIGHT`] не займёт.
    pub max_height: f32,
}

impl Table<'_> {
    /// Заголовок и три строки.
    pub const MIN_HEIGHT: f32 = HEAD_HEIGHT + MIN_ROWS;

    /// Рисует таблицу. Возвращает аккаунт, по строке которого щёлкнули.
    pub fn show(&self, ui: &mut Ui) -> Option<AccountId> {
        let font = font();
        let top = ui.cursor().top();
        // Заголовок колонок.
        let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
        let painter = ui.painter();
        let mut x = head.left();
        // На «Друзьях» первая колонка — «игрок»: это не наши аккаунты.
        let friends = self.accounts.first().is_some_and(|a| a.friend);
        for (index, title) in HEADERS.iter().enumerate() {
            let title = if index == 1 && friends { "игрок" } else { *title };
            painter.text(pos2(x, head.center().y), egui::Align2::LEFT_CENTER, title, font.clone(), theme::TEXT_HINT);
            x += COLUMNS.get(index).copied().unwrap_or(0.0);
        }
        painter.hline(head.x_range(), head.bottom() - 0.5, Stroke::new(1.0, theme::BORDER));
        ui.add_space(4.0);

        let mut clicked = None;
        egui::ScrollArea::vertical()
            .id_salt("accounts_table")
            .max_height((top + self.max_height - ui.cursor().top()).max(MIN_ROWS))
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for account in self.accounts {
                    let width = ui.available_width();
                    let (rect, response) = ui.allocate_exact_size(vec2(width, ROW_HEIGHT), Sense::click());
                    let is_cursor = self.cursor == Some(account.id);
                    if is_cursor && self.scroll_to_cursor {
                        ui.scroll_to_rect(rect, None);
                    }
                    if response.clicked() {
                        clicked = Some(account.id);
                    }
                    if ui.is_rect_visible(rect) {
                        // Отмеченная строка — с лёгкой янтарной подложкой.
                        if self.marked.contains(&account.id) && !is_cursor {
                            ui.painter().rect_filled(rect, 0, alpha(theme::ACCENT, 26));
                        }
                        self.row(ui, rect, account, is_cursor, response.hovered());
                    }
                }
            });
        clicked
    }

    fn row(&self, ui: &Ui, rect: Rect, account: &Account, is_cursor: bool, hovered: bool) {
        let painter = ui.painter_at(rect);
        if is_cursor {
            painter.rect_filled(rect, 0, theme::ACCENT);
        } else if hovered {
            painter.rect_filled(rect, 0, white(7));
        }
        // На курсор-строке весь текст тёмный — как выделение в терминале.
        // Последняя колонка не приглушается: там «в клиенте», ошибки и теги.
        let bright = |color: Color32| if is_cursor { theme::ON_ACCENT } else { color };
        let ban = ban::active(account.ban.as_ref(), unix_now());
        let ink = |color: Color32| if ban.is_some() && !is_cursor { BANNED_ROW } else { bright(color) };
        let font = font();
        let cache = account.cache.as_ref();
        let ranked = cache.map(|c| &c.ranked);
        let (solo, solo_color) = rank_cell(ranked.map(|r| r.solo.as_ref()));
        let (flex, flex_color) = rank_cell(ranked.map(|r| r.flex.as_ref()));
        let (week, week_color) = week_cell(account);
        let now = unix_now();
        // Ячейка ранга: сам ранг и, если пора, пометка о сгорании.
        let rank_job = |text: &str, color: Color32, queue: history::Queue| {
            let mut cell = job(&[(text, ink(color))], &font);
            if let Some((mark, mark_color)) = decay_mark(account, queue, now) {
                cell.append(&mark, 0.0, TextFormat::simple(font.clone(), ink(mark_color)));
            }
            cell
        };

        let recent = cache.map(CachedProfile::recent_games);
        let games = match recent.as_ref().map(Option::as_deref) {
            None => job(&[("—", ink(theme::TEXT_HINT))], &font),
            Some(None) => job(&[("нет данных", ink(theme::TEXT_HINT))], &font),
            Some(Some([])) => job(&[("нет игр", ink(theme::TEXT_HINT))], &font),
            Some(Some(games)) => {
                let mut parts = Vec::new();
                for (index, game) in games.iter().enumerate() {
                    if index > 0 {
                        parts.push((" ", ink(theme::TEXT_HINT)));
                    }
                    let (letter, color) = game_letter(game);
                    parts.push((letter, ink(color)));
                }
                job(&parts, &font)
            }
        };

        let extra = if let Some(game) = self.live.get(&account.id) {
            job(&[(&format!("● {}", game.label(now)), bright(theme::GREEN_TEXT))], &font)
        } else if self.in_client == Some(account.id) {
            job(&[("● в клиенте", bright(theme::GREEN_TEXT))], &font)
        } else if self.refreshing.contains(&account.id) {
            job(&[("обновляется…", bright(theme::ACCENT_TEXT))], &font)
        } else if let Some(error) = self.errors.get(&account.id) {
            job(&[(&short_error(error), bright(theme::RED_TEXT))], &font)
        } else {
            job(&[(&account.tags.join(" "), bright(theme::TEXT_HINT))], &font)
        };

        let cells = [
            match (self.marked.contains(&account.id), is_cursor) {
                (true, _) => job(&[("+", ink(theme::ACCENT_TEXT))], &font),
                (false, true) => job(&[("›", ink(theme::TEXT))], &font),
                (false, false) => job(&[("", ink(theme::TEXT))], &font),
            },
            job(
                &[
                    (&account.riot_id.game_name, ink(theme::TEXT)),
                    (&format!("#{}", account.riot_id.tag_line), ink(theme::TEXT_MUTED)),
                ],
                &font,
            ),
            job(&[(account.region.label(), ink(theme::TEXT_MUTED))], &font),
            rank_job(&solo, solo_color, history::Queue::Solo),
            rank_job(&flex, flex_color, history::Queue::Flex),
            job(&[(&week, ink(week_color))], &font),
            games,
            extra,
        ];
        let mut x = rect.left();
        for (index, mut cell) in cells.into_iter().enumerate() {
            if let (Some(ban), true) = (ban, index == COLUMNS.len()) {
                x += ban_badge(&painter, pos2(x, rect.center().y), ban.short_label(now), is_cursor);
            }
            let width = COLUMNS.get(index).copied().unwrap_or(rect.right() - x) - 8.0;
            // Не влезает — обрезаем с «…».
            cell.wrap = egui::text::TextWrapping::truncate_at_width(width.max(8.0));
            let galley = painter.layout_job(cell);
            painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT);
            x += COLUMNS.get(index).copied().unwrap_or(0.0);
        }
    }
}

// ----- Аккаунт из клиента, которого нет в списке -----------------------------------

/// Итог сессии: «сессия 3W 2L +17 LP». Две очереди — у каждого числа подписано, где это.
/// Где LP неизвестны, их и не пишем.
pub fn session_job(session: &history::Session, font: &FontId) -> LayoutJob {
    let record = format!("{}W {}L", session.wins(), session.losses());
    let mut out = job(&[("сессия ", theme::TEXT_HINT), (&record, theme::TEXT)], font);
    for result in &session.queues {
        let Some(lp) = result.lp else { continue };
        let text = if session.queues.len() > 1 {
            format!(" {} {}", result.queue.label().to_lowercase(), history::signed_lp(lp))
        } else {
            format!(" {}", history::signed_lp(lp))
        };
        out.append(&text, 0.0, TextFormat::simple(font.clone(), lp_color(lp)));
    }
    out
}

/// Строка «сейчас в клиенте» над таблицей; колонки — те же, что в ней.
/// `adding` — аккаунт уже добавляется. Возвращает true, если нажали «в список».
pub fn guest_strip(ui: &mut Ui, account: &Account, session: Option<&history::Session>, adding: bool) -> bool {
    let font = font();
    let mut add = false;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 58.0), Sense::hover());
    ui.painter()
        .rect(rect, 0, theme::CARD, Stroke::new(1.0, theme::BORDER), StrokeKind::Inside);

    let top = Rect::from_min_max(pos2(rect.left() + COLUMNS[0], rect.top() + 6.0), pos2(rect.right() - 12.0, rect.top() + 26.0));
    // Не `scope_builder`: он вернул бы курсор разметки внутрь рамки, и таблица легла бы на неё.
    ui.new_child(egui::UiBuilder::new().max_rect(top)).horizontal_centered(|ui| {
        ui.label(job(&[("сейчас в клиенте", theme::GREEN_TEXT), ("  нет в списке", theme::TEXT_MUTED)], &theme::mono(11.5)));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let label = if adding { "добавляю…" } else { "в список" };
            add = key_button(ui, "+", label, false).clicked() && !adding;
        });
    });

    let ranked = account.cache.as_ref().map(|c| &c.ranked);
    let (solo, solo_color) = rank_cell(ranked.map(|r| r.solo.as_ref()));
    let (flex, flex_color) = rank_cell(ranked.map(|r| r.flex.as_ref()));
    let mut games = Vec::new();
    for game in account.cache.as_ref().and_then(CachedProfile::recent_games).unwrap_or_default() {
        if !games.is_empty() {
            games.push((" ", theme::TEXT_HINT));
        }
        games.push(game_letter(game));
    }
    let cells = [
        job(&[("●", theme::GREEN_TEXT)], &font),
        job(
            &[
                (&account.riot_id.game_name, theme::TEXT),
                (&format!("#{}", account.riot_id.tag_line), theme::TEXT_MUTED),
            ],
            &font,
        ),
        job(&[(account.region.label(), theme::TEXT_MUTED)], &font),
        job(&[(&solo, solo_color)], &font),
        job(&[(&flex, flex_color)], &font),
        job(&[("", theme::TEXT_HINT)], &font),
        job(&games, &font),
        match session {
            Some(session) => session_job(session, &font),
            None => job(&[("сессия — ранговых пока нет", theme::TEXT_HINT)], &font),
        },
    ];
    let painter = ui.painter_at(rect);
    let middle = rect.top() + 41.0;
    let mut x = rect.left();
    for (index, mut cell) in cells.into_iter().enumerate() {
        // Точка у самой рамки сливалась бы с ней — чуть отступаем.
        let left = if index == 0 { x + 5.0 } else { x };
        let width = COLUMNS.get(index).copied().unwrap_or(rect.right() - x) - 8.0;
        cell.wrap = egui::text::TextWrapping::truncate_at_width(width.max(8.0));
        let galley = painter.layout_job(cell);
        painter.galley(pos2(left, middle - galley.size().y / 2.0), galley, theme::TEXT);
        x += COLUMNS.get(index).copied().unwrap_or(0.0);
    }
    add
}

// ----- Панель выбранного аккаунта ------------------------------------------------

/// Что ещё нужно панели.
pub struct Details<'a> {
    pub account: &'a Account,
    pub in_client: bool,
    /// Игра, которая идёт у аккаунта прямо сейчас.
    pub live: Option<&'a LiveGame>,
    pub refreshing: bool,
    pub error: Option<&'a AppError>,
    /// Нажата «Войти»: логин в буфере, Enter скопирует пароль.
    pub login_pending: bool,
}

impl Details<'_> {
    /// Рисует панель. Возвращает действие, если щёлкнули по игре.
    pub fn show(&self, ui: &mut Ui) -> Option<Invocation> {
        let mut action = None;
        let account = self.account;
        egui::Frame::new()
            .fill(theme::CARD)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0;
                let font = font();
                let k = theme::TEXT_HINT;

                // Строка 1: кто это и что за неделю.
                let kind = if account.friend { "друг " } else { "аккаунт " };
                let mut who = vec![(kind, k), (&account.riot_id.game_name as &str, theme::TEXT)];
                let tag = format!("#{}", account.riot_id.tag_line);
                who.push((&tag, theme::TEXT_MUTED));
                let level = account.cache.as_ref().map(|c| format!(" · ур. {}", c.summoner_level));
                if let Some(level) = &level {
                    who.push((level, theme::TEXT_MUTED));
                }
                let tags = (!account.tags.is_empty()).then(|| format!(" · {}", account.tags.join(" ")));
                if let Some(tags) = &tags {
                    who.push((tags, k));
                }
                let week = self.week_text();
                two_columns(ui, job(&who, &font), week);
                let now = unix_now();
                if let Some(ban) = ban::active(account.ban.as_ref(), now) {
                    ui.add(egui::Label::new(ban_line(ban, now, &font)).truncate());
                }

                // Строки 2–3: ранги с полоской LP и общий счёт.
                let cache = account.cache.as_ref();
                for (title, queue) in [("solo 5×5 ", history::Queue::Solo), ("flex 5×5 ", history::Queue::Flex)] {
                    let stats = cache.map(|c| queue.stats(&c.ranked));
                    let mut left = rank_line(title, stats, &font);
                    // Алмаз и выше: через сколько дней без игр ранг начнёт сгорать.
                    if let Some(decay) = decay::of_account(account, queue, unix_now()) {
                        let color = if decay.is_urgent() {
                            theme::RED_TEXT
                        } else if decay.is_warning() {
                            theme::AMBER_TEXT
                        } else {
                            k
                        };
                        let text = if decay.is_active() {
                            "  ↓ сгорает".to_string()
                        } else {
                            format!("  ↓ ≈{} дн", decay.days_left)
                        };
                        left.append(&text, 0.0, TextFormat::simple(font.clone(), color));
                    }
                    let right = match (queue, stats) {
                        (history::Queue::Solo, Some(Some(s))) => record_line("всего ", s, &font),
                        (history::Queue::Flex, _) => self.status_line(&font),
                        _ => job(&[("", k)], &font),
                    };
                    two_columns(ui, left, right);
                }

                // Последние игры: по три в колонке, щелчок — подробности.
                match cache.and_then(CachedProfile::recent_games) {
                    Some(games) if !games.is_empty() => {
                        ui.add_space(2.0);
                        let games: Vec<_> = games.into_iter().enumerate().collect();
                        let (left, right) = games.split_at(games.len().min(3));
                        ui.columns(2, |columns| {
                            for (column, list) in columns.iter_mut().zip([left, right]) {
                                column.spacing_mut().item_spacing.y = 2.0;
                                for (index, game) in list {
                                    if game_line(column, *index, game, &font) {
                                        action = Some(Invocation::on(Action::Game(*index), account.id));
                                    }
                                }
                            }
                        });
                    }
                    Some(_) => {
                        ui.label(job(&[("игр за последнее время нет", k)], &font));
                    }
                    None => {
                        ui.label(job(&[("игры ещё не загружались — r обновить", k)], &font));
                    }
                }

                // Архив: сколько игр сохранено всего — и кнопка «все игры».
                if account.archived_games > 0 {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        let total = lobby::games_count(account.archived_games as u32);
                        ui.label(job(&[("архив ", k), (&total, theme::TEXT_MUTED)], &font));
                        if key_button(ui, "m", "все игры", false).clicked() {
                            action = Some(Invocation::on(Action::Games, account.id));
                        }
                        if key_button(ui, "i", "профиль", false).clicked() {
                            action = Some(Invocation::on(Action::Profile, account.id));
                        }
                    });
                }

                if let Some(note) = account.note.lines().next().filter(|l| !l.trim().is_empty()) {
                    let mut line = job(&[("заметка ", k), (note, theme::TEXT_MUTED)], &font);
                    line.wrap = egui::text::TextWrapping::truncate_at_width(ui.available_width());
                    ui.label(line).on_hover_text(&account.note);
                }
                if self.login_pending {
                    ui.label(job(
                        &[
                            ("логин в буфере обмена — вставьте его в Riot Client, затем ", theme::ACCENT_TEXT),
                            ("enter", theme::TEXT),
                            (" скопирует пароль", theme::ACCENT_TEXT),
                        ],
                        &font,
                    ));
                }
            });
        action
    }

    /// То же изменение, что и в колонке «7д», но со счётом. Очередь подписана, если это Flex.
    fn week_text(&self) -> LayoutJob {
        let font = font();
        let k = theme::TEXT_HINT;
        let Some((queue, p)) = week_progress(self.account) else {
            return job(&[("7 дней ", k), ("без изменений", theme::TEXT_MUTED)], &font);
        };
        let title = match queue {
            history::Queue::Solo => "7 дней ",
            history::Queue::Flex => "7 дней flex ",
        };
        job(&[(title, k), (&history::signed_lp(p.lp), lp_color(p.lp)), (" · ", k), (&p.record(), theme::TEXT)], &font)
    }

    /// «обновлено 5 мин назад», «обновляется…», ошибка.
    fn status_line(&self, font: &FontId) -> LayoutJob {
        let k = theme::TEXT_HINT;
        if self.refreshing {
            return job(&[("обновляется…", theme::ACCENT_TEXT)], font);
        }
        if let Some(game) = self.live {
            let label = format!("● {}", game.label(unix_now()));
            let queue = format!(" · {}", crate::riot::models::queue_label(game.queue_id).to_lowercase());
            return job(&[(&label, theme::GREEN_TEXT), (&queue, k)], font);
        }
        let age = self
            .account
            .cache
            .as_ref()
            .map(|c| format!("обновлено {}", format::relative_time(c.fetched_at)));
        match (self.error, age) {
            (Some(error), _) => job(&[(&short_error(error), theme::RED_TEXT)], font),
            (None, Some(age)) if self.in_client => job(&[(&age, k), (" · ", k), ("● в клиенте", theme::GREEN_TEXT)], font),
            (None, Some(age)) => job(&[(&age, k)], font),
            (None, None) => job(&[("данных ещё нет — r обновить", k)], font),
        }
    }
}

/// «бан ещё 6 дн 4 ч · до пт 1 янв, 18:20 · причина: … · проверено 2 ч назад».
fn ban_line(ban: &Ban, now: i64, font: &FontId) -> LayoutJob {
    let k = theme::TEXT_HINT;
    let end = ban.until.map(|until| format!(" · до {}", format::local_datetime(until))).unwrap_or_default();
    let reason = ban.reason_text().map(|r| format!(" · причина: {r}")).unwrap_or_default();
    let how = if ban.manual { "вписан вручную" } else { "проверено" };
    let source = format!(" · {how} {}", format::relative_time(ban.checked_at));
    job(
        &[("бан ", k), (&ban.long_label(now), theme::RED_TEXT), (&end, theme::TEXT), (&reason, k), (&source, k)],
        font,
    )
}

/// Две колонки одной строкой: левая — половина ширины.
fn two_columns(ui: &mut Ui, left: LayoutJob, right: LayoutJob) {
    let width = ui.available_width();
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(vec2(width / 2.0, 18.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_width(width / 2.0);
            ui.label(left);
        });
        ui.label(right);
    });
}

/// «solo платина II ███████░░░░░░░░░░░░░ 35/100».
fn rank_line(title: &str, stats: Option<Option<&RankedStats>>, font: &FontId) -> LayoutJob {
    let k = theme::TEXT_HINT;
    match stats {
        None => job(&[(title, k), ("нет данных", k)], font),
        Some(None) => job(&[(title, k), ("без ранга", theme::TEXT_MUTED)], font),
        Some(Some(s)) => {
            let color = theme::tier_color(Some(s.tier));
            let tier = s.tier.label_ru().to_lowercase();
            let name = if s.tier.is_apex() { tier } else { format!("{tier} {}", s.division.roman()) };
            if s.tier.is_apex() {
                return job(&[(title, k), (&name, color), (&format!(" {} LP", s.lp), theme::TEXT)], font);
            }
            let filled = (s.lp.clamp(0, 100) as usize * BAR_CELLS).div_ceil(100).min(BAR_CELLS);
            let bar_on = "█".repeat(filled);
            let bar_off = "░".repeat(BAR_CELLS - filled);
            job(
                &[
                    (title, k),
                    (&format!("{name:<12}"), color),
                    (&bar_on, color),
                    (&bar_off, theme::BORDER),
                    (&format!(" {}/100", s.lp), theme::TEXT),
                ],
                font,
            )
        }
    }
}

/// «всего 35W 29L · 55%».
fn record_line(title: &str, s: &RankedStats, font: &FontId) -> LayoutJob {
    let k = theme::TEXT_HINT;
    match (s.losses, s.winrate()) {
        (Some(losses), Some(wr)) => {
            let color = if wr >= 50.0 { theme::GREEN_TEXT } else { theme::RED_TEXT };
            job(&[(title, k), (&format!("{}W {losses}L", s.wins), theme::TEXT), (" · ", k), (&format!("{wr:.0}%"), color)], font)
        }
        _ => job(&[(title, k), (&format!("{}W", s.wins), theme::TEXT), (" · поражения скрыты", k)], font),
    }
}

/// «1 W экко 14/5/7 27:25 4 дн» — щелчок открывает подробности. Возвращает true при щелчке.
fn game_line(ui: &mut Ui, index: usize, game: &MatchSummary, font: &FontId) -> bool {
    let k = theme::TEXT_HINT;
    let (letter, color) = game_letter(game);
    let champion = match_view::champion_name(&game.me).to_lowercase();
    let line = job(
        &[
            (&format!("{} ", index + 1), theme::ACCENT_TEXT),
            (letter, color),
            (" ", k),
            (&format!("{champion:<10.10}"), theme::TEXT),
            (&format!(" {:<9}", game.kda()), theme::TEXT),
            (&format!(" {:>5}", match_view::duration(game.duration_secs)), k),
            (&format!("  {}", format::relative_time(game.played_at)), k),
        ],
        font,
    );
    let response = ui
        .add(egui::Label::new(line).sense(Sense::click()).truncate())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(format!("{} — подробности игры", index + 1));
    if response.hovered() {
        ui.painter().rect_filled(response.rect.expand(1.0), 0, white(8));
    }
    response.clicked()
}

// ----- Подсказки клавиш, командная строка, справка -------------------------------

/// Одна подсказка в нижней строке: клавиша, подпись и что делает.
pub struct Hint {
    pub key: &'static str,
    pub label: &'static str,
    pub action: Action,
    /// Подсветить (например, «enter пароль» после «Войти»).
    pub accent: bool,
}

impl Hint {
    pub fn new(key: &'static str, label: &'static str, action: Action) -> Self {
        Self {
            key,
            label,
            action,
            accent: false,
        }
    }
}

/// Строка подсказок «enter войти · p пароль …». Каждая подсказка — ещё и кнопка.
pub fn hints_bar(ui: &mut Ui, hints: &[Hint]) -> Option<Action> {
    let mut pressed = None;
    ui.horizontal_centered(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        for hint in hints {
            if key_button(ui, hint.key, hint.label, hint.accent).clicked() {
                pressed = Some(hint.action.clone());
            }
        }
    });
    pressed
}

/// Кнопка в виде клавиши с подписью: «[enter] войти». `accent` — янтарная клавиша.
pub fn key_button(ui: &mut Ui, key: &str, label: &str, accent: bool) -> egui::Response {
    let font = theme::mono(11.5);
    let (key_color, key_bg, label_color) = if accent {
        (theme::ON_ACCENT, theme::ACCENT, theme::ACCENT_TEXT)
    } else {
        (theme::TEXT, theme::BORDER, theme::TEXT_MUTED)
    };
    let key = ui.painter().layout_no_wrap(key.to_string(), font.clone(), key_color);
    let label = ui.painter().layout_no_wrap(label.to_string(), font, label_color);
    let size = vec2(key.size().x + 10.0 + 6.0 + label.size().x, 18.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let key_rect = Rect::from_min_size(rect.min, vec2(key.size().x + 10.0, rect.height()));
    let painter = ui.painter();
    if response.hovered() {
        painter.rect_filled(rect.expand(2.0), 2, white(8));
    }
    painter.rect_filled(key_rect, 2, key_bg);
    painter.galley(key_rect.center() - key.size() / 2.0, key, key_color);
    painter.galley(
        pos2(key_rect.right() + 6.0, rect.center().y - label.size().y / 2.0),
        label,
        label_color,
    );
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// Открытая командная строка.
#[derive(Default)]
pub struct CommandLine {
    pub input: String,
    /// Какая подсказка выбрана (↑ ↓).
    pub selected: usize,
}

/// Что сделали в командной строке.
pub enum CommandEvent {
    None,
    Close,
    Run(Invocation),
}

impl CommandLine {
    /// Рисует строку «:войти fr0st▌» и подсказки над ней (слой поверх окна).
    /// `suggestions` посчитаны окном по текущему тексту.
    pub fn show(&mut self, ui: &mut Ui, suggestions: &[Suggestion]) -> CommandEvent {
        let id = egui::Id::unique("command_line");
        // ↑ ↓ Tab Enter Esc забираем до поля ввода: однострочное поле само двигало бы
        // курсор в начало и конец.
        let (up, down, tab, enter, escape) = ui.input_mut(|i| {
            (
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Tab),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
            )
        });
        let count = suggestions.len();
        if count > 0 {
            if up {
                self.selected = (self.selected + count - 1) % count;
            }
            if down {
                self.selected = (self.selected + 1) % count;
            }
            self.selected = self.selected.min(count - 1);
        }
        let current = suggestions.get(self.selected);

        let mut event = CommandEvent::None;
        if escape {
            return CommandEvent::Close;
        }
        if tab && let Some(s) = current {
            self.input = s.completion.clone();
            self.selected = 0;
            move_cursor_to_end(ui.ctx(), id, &self.input);
        }
        if enter {
            match current {
                Some(Suggestion { run: Some(run), .. }) => event = CommandEvent::Run(run.clone()),
                // Команде нужно продолжение («сортировка …») — дописываем, как Tab.
                Some(s) => {
                    self.input = s.completion.clone();
                    self.selected = 0;
                    move_cursor_to_end(ui.ctx(), id, &self.input);
                }
                None if self.input.trim().is_empty() => event = CommandEvent::Close,
                None => {}
            }
        }

        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.label(RichText::new(":").font(theme::mono(13.0)).color(theme::ACCENT_TEXT));
            let before = self.input.clone();
            let edit = egui::TextEdit::singleline(&mut self.input)
                .id(id)
                .font(theme::mono(13.0))
                .text_color(theme::TEXT)
                .frame(egui::Frame::NONE)
                .hint_text(RichText::new("команда или ник — например «войти fr0st»").color(theme::TEXT_HINT))
                .desired_width(ui.available_width());
            let response = ui.add(edit);
            if !response.has_focus() {
                response.request_focus();
            }
            if self.input != before {
                self.selected = 0;
            }
        });

        // Подсказки — над строкой, слоем поверх окна.
        if !suggestions.is_empty() {
            let bottom = ui.min_rect().top() - 4.0;
            let left = ui.min_rect().left();
            egui::Area::new(egui::Id::unique("command_suggestions"))
                .order(egui::Order::Foreground)
                .fixed_pos(pos2(left, bottom))
                .pivot(egui::Align2::LEFT_BOTTOM)
                .interactable(true)
                .show(ui.ctx(), |ui| {
                    egui::Frame::new()
                        .fill(theme::CARD)
                        .stroke(Stroke::new(1.0, theme::BORDER))
                        .inner_margin(Margin::symmetric(0, 4))
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            for (index, s) in suggestions.iter().enumerate() {
                                if suggestion_row(ui, s, index == self.selected) {
                                    match &s.run {
                                        Some(run) => event = CommandEvent::Run(run.clone()),
                                        None => {
                                            self.input = s.completion.clone();
                                            move_cursor_to_end(ui.ctx(), id, &self.input);
                                        }
                                    }
                                }
                            }
                        });
                });
        }
        event
    }
}

/// Одна подсказка: «войти fr0stl4nce#1111   логин в буфер…». Возвращает true при щелчке.
fn suggestion_row(ui: &mut Ui, s: &Suggestion, selected: bool) -> bool {
    let font = theme::mono(12.5);
    let (rect, response) = ui.allocate_exact_size(vec2(520.0, 24.0), Sense::click());
    let painter = ui.painter();
    if selected {
        painter.rect_filled(rect, 0, alpha(theme::ACCENT, 34));
        painter.vline(rect.left() + 1.0, rect.y_range(), Stroke::new(2.0, theme::ACCENT));
    } else if response.hovered() {
        painter.rect_filled(rect, 0, white(6));
    }
    let mut label = job(&[(&s.label, if selected { theme::TEXT } else { theme::TEXT_MUTED })], &font);
    label.wrap = egui::text::TextWrapping::truncate_at_width(300.0);
    let galley = painter.layout_job(label);
    painter.galley(pos2(rect.left() + 12.0, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT);
    let hint = painter.layout_no_wrap(s.hint.to_string(), theme::mono(11.0), theme::TEXT_HINT);
    painter.galley(pos2(rect.right() - hint.size().x - 12.0, rect.center().y - hint.size().y / 2.0), hint, theme::TEXT_HINT);
    response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

/// Курсор поля ввода — в конец текста (после Tab-дополнения).
fn move_cursor_to_end(ctx: &egui::Context, id: egui::Id, text: &str) {
    if let Some(mut state) = egui::TextEdit::load_state(ctx, id) {
        let end = egui::text::CCursor::new(text.chars().count());
        state.cursor.set_char_range(Some(egui::text_selection::CCursorRange::one(end)));
        state.store(ctx, id);
    }
}

/// Окно справки по клавишам. Возвращает true, если его закрыли.
pub fn help(ctx: &egui::Context) -> bool {
    let close_keys = ctx.input_mut(|i| {
        i.consume_key(egui::Modifiers::NONE, egui::Key::F1)
            || i.events.iter().any(|e| matches!(e, egui::Event::Text(t) if t == "?"))
    });
    let mut close = close_keys;
    // Окно может быть низким: разделы — в две колонки, а если и так не влезает — прокрутка.
    // Высота задана явно (min_scrolled_height), как в окне игры: иначе в модальном окне
    // прокрутка берёт место с прошлого кадра и сжимается.
    let height = (ctx.content_rect().height() - 150.0).max(160.0);
    let modal = egui::Modal::new(egui::Id::unique("help"))
        .frame(theme::dialog_frame().inner_margin(Margin::symmetric(22, 16)))
        .show(ctx, |ui| {
            ui.set_width(860.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("горячие клавиши").font(theme::mono(15.0)).color(theme::TEXT).semibold());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close |= key_button(ui, "esc", "закрыть", false).clicked();
                });
            });
            ui.label(
                RichText::new("буквы работают в любой раскладке; пока набираете текст, они не срабатывают")
                    .font(theme::mono(11.5))
                    .color(theme::TEXT_HINT),
            );
            ui.add_space(6.0);
            egui::ScrollArea::vertical()
                .max_height(height)
                .min_scrolled_height(height.min(440.0))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.columns(2, |columns| {
                        // Слева «список» и «везде», справа — «аккаунт» и «лобби».
                        for (column, sections) in columns.iter_mut().zip([[0, 3].as_slice(), [1, 2].as_slice()]) {
                            for &index in sections {
                                if let Some(section) = keymap::HELP.get(index) {
                                    help_section(column, section);
                                }
                            }
                        }
                    });
                });
        });
    close || modal.should_close()
}

/// Раздел справки: «— список» и строки «клавиши  что делают».
fn help_section(ui: &mut Ui, section: &keymap::HelpSection) {
    ui.add_space(8.0);
    ui.label(RichText::new(format!("— {}", section.title)).font(theme::mono(12.0)).color(theme::ACCENT_TEXT));
    ui.add_space(2.0);
    for (keys, what) in section.rows {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let (rect, _) = ui.allocate_exact_size(vec2(124.0, 17.0), Sense::hover());
            ui.painter().text(rect.left_center(), egui::Align2::LEFT_CENTER, *keys, theme::mono(12.0), theme::TEXT);
            ui.add(egui::Label::new(RichText::new(*what).font(theme::mono(12.0)).color(theme::TEXT_MUTED)).wrap());
        });
        ui.add_space(2.0);
    }
}

/// Рамка вокруг области, в которой сейчас фокус клавиатуры (поиск), — янтарная.
pub fn focus_outline(ui: &Ui, rect: Rect) {
    ui.painter().rect_stroke(rect, 2, Stroke::new(1.0, alpha(theme::ACCENT, 160)), StrokeKind::Inside);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riot::{Division, PlayerStats, Region, RiotId, Tier};

    fn account() -> Account {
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
        cache: None,
        history: vec![],
        archived_games: 0,
        ranked_games: vec![],
    }
    }

    /// Таблица идёт под рамкой «сейчас в клиенте», а не поверх неё.
    #[test]
    fn table_starts_below_the_guest_strip() {
        let (mut top, mut after) = (0.0, 0.0);
        egui::Context::default()
            .run_ui(egui::RawInput::default(), |ui| {
                top = ui.cursor().top();
                guest_strip(ui, &account(), None, false);
                after = ui.cursor().top();
            })
            .drop_without_applying_deltas();
        assert!(after >= top + 58.0, "рамка с {top}, дальше с {after}");
    }

    #[test]
    fn list_scrolls_to_the_cursor() {
        let view = ROW_HEIGHT * 5.0;
        assert_eq!(offset_to_cursor(2, 0.0, view), 0.0, "и так видно");
        assert_eq!(offset_to_cursor(5, 0.0, view), ROW_HEIGHT, "на строку ниже");
        assert_eq!(offset_to_cursor(1, ROW_HEIGHT * 3.0, view), ROW_HEIGHT, "наверх");
        assert_eq!(offset_to_cursor(0, 0.0, ROW_HEIGHT), 0.0);
    }

    /// «7 дней» в панели — та же очередь и то же число, что в колонке «7д».
    #[test]
    fn week_in_the_panel_matches_the_table() {
        let point = |queue, days_ago: i64, lp, wins| history::RankPoint {
            queue,
            taken_at: unix_now() - days_ago * DAY,
            stats: RankedStats { tier: Tier::Gold, division: Division::Two, lp, wins, losses: Some(3) },
        };
        let mut account = account();
        // Ячейка таблицы, текст панели и цвет LP в ней.
        let mut week = |history: Vec<history::RankPoint>| {
            account.history = history;
            let (cell, _) = week_cell(&account);
            let details =
                Details { account: &account, in_client: false, live: None, refreshing: false, error: None, login_pending: false };
            let text = details.week_text();
            (cell, text.text.clone(), text.sections[1].format.color)
        };
        use history::Queue::{Flex, Solo};
        let flex = [point(Flex, 9, 10, 5), point(Flex, 2, 28, 6)];
        let both = [&flex[..], &[point(Solo, 9, 60, 5), point(Solo, 2, 42, 5)]].concat();
        assert_eq!(week(both), ("−18".into(), "7 дней −18 LP · 0W 0L".into(), theme::RED_TEXT));
        assert_eq!(week(flex.to_vec()), ("+18".into(), "7 дней flex +18 LP · 1W 0L".into(), theme::GREEN_TEXT));
        let even = vec![point(Solo, 9, 50, 5), point(Solo, 2, 50, 6)];
        assert_eq!(week(even), ("±0".into(), "7 дней ±0 LP · 1W 0L".into(), theme::TEXT_MUTED));
        assert_eq!(week(vec![]), ("·".into(), "7 дней без изменений".into(), theme::TEXT_MUTED));
    }

    /// W и L — только у игр, которые идут в счёт.
    #[test]
    fn uncounted_games_get_a_dot() {
        let letter = |queue_id: i32, win: bool, remake: bool| {
            let game = MatchSummary {
                id: String::new(),
                win,
                remake,
                queue_id,
                played_at: 0,
                duration_secs: 0,
                stats_version: 0,
                me: PlayerStats::default(),
            };
            game_letter(&game).0
        };
        assert_eq!((letter(420, true, false), letter(420, false, false)), ("W", "L"));
        assert_eq!(letter(420, true, true), "·", "ремейк");
        assert_eq!(letter(3140, true, false), "·", "тренировка");
        assert_eq!(letter(0, false, false), "·", "своя игра");
    }
}
