//! Окно «Профиль» (клавиша i): статистика аккаунта по архиву игр. Сверху — ранги
//! и оценка сгорания, общий итог (винрейт, KDA, CS и урон в минуту), последние игры
//! буквами W/L; ниже — таблица чемпионов, напарников (с кем играли вместе) или наказаний.
//!
//! Клавиши: Tab — очередь, ← → — период, s — сортировка, n — чемпионы / напарники /
//! наказания, Enter — напарник на OP.GG или раскрыть наказание, c — скопировать его сообщения, ↑ ↓ PgUp PgDn Home End — курсор, Esc — закрыть.

use std::collections::HashMap;

use eframe::egui::{self, Align, Layout, Margin, Rect, RichText, Sense, Stroke, pos2, vec2};

use crate::ban;
use crate::decay;
use crate::error::AppError;
use crate::history::{DAY, Queue};
use crate::lobby::{self, Position};
use crate::penalty::{GameChat, Penalty};
use crate::profile::{self, ChampionSort, ChampionStats, PARTNER_MIN_GAMES, PartnerStats, Totals};
use crate::riot::{Inventory, MatchSummary, RiotId};
use crate::storage::{Account, AccountId, ArchivedPlayer, unix_now};
use crate::ui::format;
use crate::ui::games_view::Filter;
use crate::ui::match_view;
use crate::ui::terminal::{self, FONT, ROW_HEIGHT, job};
use crate::ui::theme::{self, Weight, white};

/// Ширины колонок: курсор, чемпион, игр, W-L, винрейт, KDA, K/D/A, CS/мин, урон/мин;
/// дальше — «последняя игра».
const COLUMNS: [f32; 9] = [16.0, 150.0, 50.0, 70.0, 132.0, 58.0, 112.0, 60.0, 70.0];
const HEADERS: [&str; 10] = ["", "чемпион", "игр", "w-l", "винрейт", "kda", "k/d/a", "cs/м", "урон/м", "последняя"];
/// Таблица напарников: курсор, игрок, игр, W-L, винрейт, KDA, K/D/A; дальше — «последняя».
const PARTNER_COLUMNS: [f32; 7] = [16.0, 230.0, 50.0, 70.0, 132.0, 58.0, 112.0];
const PARTNER_HEADERS: [&str; 8] = ["", "игрок", "игр", "w-l", "винрейт вместе", "kda", "k/d/a", "последняя"];
const WIDTH: f32 = 820.0;

/// Какая таблица под итогом (клавиша n).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Table {
    Champions,
    Partners,
    Penalties,
}

impl Table {
    const ALL: [Self; 3] = [Self::Champions, Self::Partners, Self::Penalties];

    fn label(self) -> &'static str {
        match self {
            Self::Champions => "чемпионы",
            Self::Partners => "напарники",
            Self::Penalties => "наказания",
        }
    }
}
/// Сколько клеток в полоске винрейта.
const BAR_CELLS: usize = 10;
/// Сколько последних игр показать буквами W/L.
const FORM_GAMES: usize = 24;

/// За какое время считать (← →): последние N игр или последние N дней.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Period {
    Last20,
    Last50,
    Month,
    Quarter,
    All,
}

impl Period {
    const ALL: [Self; 5] = [Self::Last20, Self::Last50, Self::Month, Self::Quarter, Self::All];

    fn label(self) -> &'static str {
        match self {
            Self::Last20 => "20 игр",
            Self::Last50 => "50 игр",
            Self::Month => "30 дней",
            Self::Quarter => "90 дней",
            Self::All => "всё время",
        }
    }

    /// С какого момента (unix-время) игры входят в период.
    fn since(self, now: i64) -> i64 {
        match self {
            Self::Month => now - 30 * DAY,
            Self::Quarter => now - 90 * DAY,
            Self::Last20 | Self::Last50 | Self::All => i64::MIN,
        }
    }

    /// Сколько последних игр (под фильтром очереди) брать; `usize::MAX` — без ограничения.
    fn limit(self) -> usize {
        match self {
            Self::Last20 => 20,
            Self::Last50 => 50,
            Self::Month | Self::Quarter | Self::All => usize::MAX,
        }
    }
}

/// Следующий (или предыдущий) элемент списка по кругу.
fn cycle<T: Copy + PartialEq>(all: &[T], current: T, forward: bool) -> T {
    let index = all.iter().position(|x| *x == current).unwrap_or(0);
    let step = if forward { 1 } else { all.len() - 1 };
    all[(index + step) % all.len()]
}

/// Открытое окно «Профиль».
pub struct ProfileView {
    pub account: AccountId,
    /// Все игры из архива, новые первыми. `None` — ещё грузятся.
    pub games: Option<Result<Vec<MatchSummary>, AppError>>,
    /// Инвентарь: `None` — ещё грузится, `Some(None)` — этот аккаунт в клиенте ещё не видели.
    pub inventory: Option<Option<Inventory>>,
    /// Союзники по играм: номер игры → Riot ID. `None` — ещё грузятся.
    pub teammates: Option<Result<HashMap<String, Vec<RiotId>>, AppError>>,
    /// Карточки наказаний, новые первыми. `None` — ещё грузятся.
    pub penalties: Option<Vec<Penalty>>,
    /// Попросили подробности этой игры (из карточки наказания) — окно откроет приложение.
    pub open_match: Option<MatchSummary>,
    /// Какая карточка раскрыта.
    open_penalty: Option<usize>,
    filter: Filter,
    period: Period,
    sort: ChampionSort,
    table: Table,
    cursor: usize,
    scroll_to_cursor: bool,
    offset: f32,
    /// Нажали Enter — открыть строку под курсором (напарника на OP.GG).
    open_cursor: bool,
    /// Посчитанные таблицы; `None` — пересчитать.
    computed: Option<Computed>,
}

/// Игры под фильтром и периодом и таблицы по ним. Считаются, только когда меняется
/// что-то из ключа, а не на каждом кадре: в архиве бывают тысячи игр.
struct Computed {
    /// Фильтр, период, сортировка, минута (период «30 дней» сдвигается со временем),
    /// сколько игр и сколько игр с союзниками.
    key: (Filter, Period, ChampionSort, i64, usize, usize),
    games: Vec<MatchSummary>,
    champions: Vec<ChampionStats>,
    partners: Vec<PartnerStats>,
}

impl ProfileView {
    pub fn new(account: AccountId) -> Self {
        Self {
            account,
            games: None,
            inventory: None,
            teammates: None,
            penalties: None,
            open_match: None,
            open_penalty: Some(0),
            filter: Filter::All,
            period: Period::All,
            sort: ChampionSort::Games,
            table: Table::Champions,
            cursor: 0,
            scroll_to_cursor: false,
            offset: 0.0,
            open_cursor: false,
            computed: None,
        }
    }

    /// Только для отладки (LOLAM_DEBUG_PAGE=penalties): выдуманные карточки по играм аккаунта.
    pub fn debug_penalties(account: AccountId, games: &[MatchSummary]) -> Self {
        let now = unix_now();
        let list = |texts: &[&str]| texts.iter().map(|t| t.to_string()).collect::<Vec<_>>();
        let id = |index: usize| games.get(index).and_then(game_number).or(Some(482_113_907));
        let card = |until, chats| Penalty {
            kind: "CHAT_RESTRICTION".into(),
            reason: "VERBAL_ABUSE".into(),
            until: Some(until),
            chats,
            riot_text: "Ваше общение в этих играх нарушило правила поведения.".into(),
            saved_at: now - DAY,
            ..Penalty::default()
        };
        let first = GameChat {
            game_id: id(0),
            before: list(&["опять мид забрали, ну спасибо"]),
            during: list(&["лес ты вообще играешь?", "худший лесник на сервере, удали игру"]),
            after: list(&["репорт лесу, 0 пользы"]),
        };
        let second = GameChat { game_id: Some(482_098_251), during: list(&["бот, хватит умирать"]), ..GameChat::default() };
        let old = GameChat { during: list(&["топ, ты бот?"]), ..GameChat::default() };
        Self {
            penalties: Some(vec![card(now + 6 * DAY + 4 * 3600, vec![first, second]), card(now - 80 * DAY, vec![old])]),
            table: Table::Penalties,
            ..Self::new(account)
        }
    }

    /// Пришли игры из архива (`Event::GamesLoaded`).
    pub fn set_games(&mut self, games: Result<Vec<MatchSummary>, AppError>) {
        self.games = Some(games);
        self.computed = None;
    }

    /// Пришли игроки из архива (`Event::PlayersLoaded`) — запоминаем из них только союзников.
    pub fn players_loaded(&mut self, result: &Result<HashMap<String, Vec<ArchivedPlayer>>, AppError>) {
        self.teammates = Some(result.as_ref().map(profile::teammates).map_err(Clone::clone));
        self.computed = None;
    }

    /// Пересчитать игры и таблицы, если с прошлого кадра что-то поменялось.
    fn computed(&mut self, now: i64) -> Computed {
        let games_len = match &self.games {
            Some(Ok(games)) => games.len(),
            _ => 0,
        };
        let teammates_len = match &self.teammates {
            Some(Ok(teammates)) => teammates.len(),
            _ => 0,
        };
        let key = (self.filter, self.period, self.sort, now / 60, games_len, teammates_len);
        if let Some(computed) = self.computed.take()
            && computed.key == key
        {
            return computed;
        }
        let games: Vec<MatchSummary> = self.visible(now).into_iter().cloned().collect();
        let champions = profile::champions(&games, self.sort);
        let partners = self.partners(&games);
        Computed { key, games, champions, partners }
    }

    /// Напарники по играм под фильтром и периодом; пусто, пока союзники не загружены.
    fn partners(&self, games: &[MatchSummary]) -> Vec<PartnerStats> {
        match &self.teammates {
            Some(Ok(teammates)) => profile::partners(games, teammates, self.sort),
            _ => Vec::new(),
        }
    }

    /// Игры под текущими фильтром и периодом, новые первыми. Тренировок и своих игр здесь нет.
    fn visible(&self, now: i64) -> Vec<&MatchSummary> {
        let since = self.period.since(now);
        match &self.games {
            Some(Ok(games)) => games
                .iter()
                .filter(|g| !g.is_custom() && self.filter.accepts(g) && g.played_at >= since)
                .take(self.period.limit())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// Рисует окно. `keys` — false, если поверх открыты подробности игры: тогда клавиши
    /// достаются им. Возвращает true — «закрыть».
    pub fn show(&mut self, ctx: &egui::Context, keys: bool, account: &Account) -> bool {
        let now = unix_now();
        // Забираем посчитанное на время кадра (окну нужен &mut self) и кладём обратно в конце.
        let computed = self.computed(now);
        let close = self.draw(ctx, keys, account, now, &computed);
        self.computed = Some(computed);
        close
    }

    fn draw(&mut self, ctx: &egui::Context, keys: bool, account: &Account, now: i64, computed: &Computed) -> bool {
        let (games, champions, partners) = (&computed.games, &computed.champions, &computed.partners);
        let count = match self.table {
            Table::Champions => champions.len(),
            Table::Partners => partners.len(),
            Table::Penalties => self.penalties.as_ref().map_or(0, Vec::len),
        };
        if keys {
            self.handle_keys(ctx, count);
        }
        // Enter на напарнике — его профиль на OP.GG, на наказании — раскрыть или свернуть.
        if std::mem::take(&mut self.open_cursor) {
            match self.table {
                Table::Champions => {}
                Table::Partners => {
                    if let Some(partner) = partners.get(self.cursor) {
                        let url = lobby::opgg_profile_url(account.region, &partner.riot_id);
                        ctx.open_url(egui::OpenUrl::new_tab(url));
                    }
                }
                Table::Penalties => self.toggle_penalty(self.cursor),
            }
        }

        let mut close = false;
        let height = (ctx.content_rect().height() - 410.0).max(ROW_HEIGHT * 3.0);
        let modal = egui::Modal::new(egui::Id::unique("profile_view"))
            .frame(theme::dialog_frame().inner_margin(Margin::symmetric(20, 16)))
            .show(ctx, |ui| {
                ui.set_width(WIDTH);
                ui.spacing_mut().item_spacing.y = 4.0;
                close = header(ui, account, now);
                inventory_line(ui, self.inventory.as_ref());
                ui.add_space(4.0);
                self.switches(ui);
                separator(ui);
                match &self.games {
                    // Наказания от архива игр не зависят: место итога тоже им.
                    _ if self.table == Table::Penalties => self.penalties_list(ui, keys, now, height + 100.0),
                    None => {
                        ui.label(RichText::new("загружаю архив…").font(theme::mono(FONT)).color(theme::TEXT_MUTED));
                    }
                    Some(Err(error)) => {
                        ui.label(RichText::new(format!("! {error}")).font(theme::mono(FONT)).color(theme::RED_TEXT));
                    }
                    Some(Ok(_)) if games.is_empty() => {
                        ui.label(
                            RichText::new("игр за этот период нет — попробуйте другой период (← →) или очередь (tab)")
                                .font(theme::mono(FONT))
                                .color(theme::TEXT_HINT),
                        );
                    }
                    Some(Ok(_)) => {
                        summary(ui, games);
                        separator(ui);
                        match self.table {
                            Table::Champions => {
                                self.table(ui, &HEADERS, &COLUMNS, champions.len(), height, |ui, rect, index, cursor, hovered| {
                                    row(ui, rect, &champions[index], cursor, hovered);
                                });
                            }
                            Table::Partners => self.partners_table(ui, partners, height),
                            Table::Penalties => {}
                        }
                    }
                }
            });
        close || (keys && modal.should_close())
    }

    fn handle_keys(&mut self, ctx: &egui::Context, count: usize) {
        use egui::Key;
        let none = egui::Modifiers::NONE;
        let (up, down, page_up, page_down, home, end, tab, left, right, sort, switch, enter) = ctx.input_mut(|i| {
            (
                i.consume_key(none, Key::ArrowUp) || i.consume_key(none, Key::K),
                i.consume_key(none, Key::ArrowDown) || i.consume_key(none, Key::J),
                i.consume_key(none, Key::PageUp),
                i.consume_key(none, Key::PageDown),
                i.consume_key(none, Key::Home),
                i.consume_key(none, Key::End),
                i.consume_key(none, Key::Tab),
                i.consume_key(none, Key::ArrowLeft),
                i.consume_key(none, Key::ArrowRight),
                i.consume_key(none, Key::S),
                i.consume_key(none, Key::N),
                i.consume_key(none, Key::Enter),
            )
        });
        self.open_cursor |= enter;
        if tab {
            self.filter = cycle(&Filter::ALL, self.filter, true);
        }
        if left || right {
            self.period = cycle(&Period::ALL, self.period, right);
        }
        if sort {
            self.sort = cycle(&ChampionSort::ALL, self.sort, true);
        }
        if switch {
            self.table = cycle(&Table::ALL, self.table, true);
        }
        if tab || left || right || sort || switch {
            // Список стал другим — курсор в начало.
            self.cursor = 0;
            self.scroll_to_cursor = true;
            return;
        }
        if count == 0 {
            self.cursor = 0;
            return;
        }
        let last = count - 1;
        let before = self.cursor;
        if up {
            self.cursor = self.cursor.saturating_sub(1);
        }
        if down {
            self.cursor += 1;
        }
        if page_up {
            self.cursor = self.cursor.saturating_sub(10);
        }
        if page_down {
            self.cursor += 10;
        }
        if home {
            self.cursor = 0;
        }
        if end {
            self.cursor = last;
        }
        self.cursor = self.cursor.min(last);
        self.scroll_to_cursor |= self.cursor != before;
    }

    /// Переключатели: очередь, период, сортировка. Каждое слово — ещё и кнопка.
    fn switches(&mut self, ui: &mut egui::Ui) {
        let font = theme::mono(FONT);
        let mut changed = false;
        // Одно слово-кнопка; возвращает true при щелчке.
        let word = |ui: &mut egui::Ui, text: &str, active: bool| {
            let color = if active { theme::ACCENT_TEXT } else { theme::TEXT_MUTED };
            ui.add(egui::Label::new(RichText::new(text).font(font.clone()).color(color)).sense(Sense::click()))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            terminal::key_button(ui, "tab", "очередь", false);
            for filter in Filter::ALL {
                if word(ui, filter.label(), filter == self.filter) {
                    self.filter = filter;
                    changed = true;
                }
            }
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            terminal::key_button(ui, "← →", "период", false);
            for period in Period::ALL {
                if word(ui, period.label(), period == self.period) {
                    self.period = period;
                    changed = true;
                }
            }
            ui.add_space(16.0);
            terminal::key_button(ui, "s", "сортировка", false);
            for sort in ChampionSort::ALL {
                if word(ui, sort.label(), sort == self.sort) {
                    self.sort = sort;
                    changed = true;
                }
            }
        });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            terminal::key_button(ui, "n", "таблица", false);
            for table in Table::ALL {
                // У наказаний — ещё и сколько их: иначе о карточке не узнать, не открыв таблицу.
                let count = self.penalties.as_ref().map_or(0, Vec::len);
                let label = match table {
                    Table::Penalties if count > 0 => format!("{} {count}", table.label()),
                    _ => table.label().to_string(),
                };
                if word(ui, &label, table == self.table) {
                    self.table = table;
                    changed = true;
                }
            }
            if self.table == Table::Partners {
                ui.add_space(16.0);
                terminal::key_button(ui, "enter", "op.gg", false);
            }
            if self.table == Table::Penalties && self.penalties.as_ref().is_some_and(|p| !p.is_empty()) {
                ui.add_space(16.0);
                if terminal::key_button(ui, "enter", "раскрыть", false).clicked() {
                    self.toggle_penalty(self.cursor);
                }
            }
        });
        if changed {
            self.cursor = 0;
            self.scroll_to_cursor = true;
        }
    }

    /// Таблица напарников — или подсказка, почему она пустая.
    fn partners_table(&mut self, ui: &mut egui::Ui, partners: &[PartnerStats], height: f32) {
        let hint = |ui: &mut egui::Ui, text: &str, color| {
            ui.label(RichText::new(text).font(theme::mono(FONT)).color(color));
        };
        match &self.teammates {
            None => hint(ui, "загружаю напарников…", theme::TEXT_MUTED),
            Some(Err(error)) => hint(ui, &format!("! {error}"), theme::RED_TEXT),
            Some(Ok(_)) if partners.is_empty() => hint(
                ui,
                &format!(
                    "напарников нет: нужно хотя бы {PARTNER_MIN_GAMES} игры в одной команде с одним игроком \
                     (считаются игры, у которых загружены подробности)"
                ),
                theme::TEXT_HINT,
            ),
            Some(Ok(_)) => {
                self.table(ui, &PARTNER_HEADERS, &PARTNER_COLUMNS, partners.len(), height, |ui, rect, index, cursor, hovered| {
                    partner_row(ui, rect, &partners[index], cursor, hovered);
                });
            }
        }
    }

    fn toggle_penalty(&mut self, index: usize) {
        self.open_penalty = (self.open_penalty != Some(index)).then_some(index);
    }

    /// Наказания: строка на карточку, раскрытая — с сообщениями.
    fn penalties_list(&mut self, ui: &mut egui::Ui, keys: bool, now: i64, height: f32) {
        let hint = |ui: &mut egui::Ui, text: &str| {
            ui.add(egui::Label::new(RichText::new(text).font(theme::mono(FONT)).color(theme::TEXT_HINT)).wrap());
        };
        // Забираем список на время кадра: строкам нужен &mut self.
        let Some(penalties) = self.penalties.take() else {
            hint(ui, "загружаю наказания…");
            return;
        };
        if penalties.is_empty() {
            hint(
                ui,
                "наказаний программа не видела: карточку с сообщениями она запоминает, когда вы входите \
                 в наказанный аккаунт в клиенте League на этом компьютере",
            );
        }
        let scroll = std::mem::take(&mut self.scroll_to_cursor);
        egui::ScrollArea::vertical()
            .id_salt("profile_penalties")
            .max_height(height)
            // Без этого список в окне сжимается до нескольких строк, даже когда место есть.
            .min_scrolled_height(height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for (index, penalty) in penalties.iter().enumerate() {
                    let open = self.open_penalty == Some(index);
                    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::click());
                    penalty_row(ui, rect, penalty, now, open, index == self.cursor, response.hovered());
                    if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        self.cursor = index;
                        self.toggle_penalty(index);
                    }
                    if scroll && index == self.cursor {
                        ui.scroll_to_rect(rect, None);
                    }
                    if open {
                        self.penalty_card(ui, keys, penalty);
                    }
                }
            });
        self.penalties = Some(penalties);
    }

    /// Раскрытая карточка: сообщения по играм, текст Riot, «скопировать».
    fn penalty_card(&mut self, ui: &mut egui::Ui, keys: bool, penalty: &Penalty) {
        let font = theme::mono(FONT);
        let k = theme::TEXT_HINT;
        let frame = egui::Frame::new().inner_margin(Margin { left: 16, right: 8, top: 4, bottom: 8 });
        frame.show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            if penalty.messages_count() == 0 {
                ui.label(job(&[("Riot не прислал сообщения", theme::TEXT_MUTED)], &font));
            }
            for chat in &penalty.chats {
                self.chat_box(ui, chat);
            }
            if !penalty.riot_text.is_empty() {
                let text = job(&[("от Riot: ", k), (&penalty.riot_text, theme::TEXT_MUTED)], &font);
                ui.add(egui::Label::new(text).wrap());
            }
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                let saved = format!("сохранено {}", format::local_datetime(penalty.saved_at));
                ui.label(job(&[(&saved, k)], &font));
                if penalty.messages_count() > 0 {
                    let clicked = terminal::key_button(ui, "c", "скопировать сообщения", false).clicked();
                    let pressed = keys && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::C));
                    if clicked || pressed {
                        ui.ctx().copy_text(messages_text(penalty));
                    }
                }
            });
        });
    }

    /// Сообщения одной игры. Игра есть в архиве — с чемпионом, счётом и кнопкой «игра».
    fn chat_box(&mut self, ui: &mut egui::Ui, chat: &GameChat) {
        let font = theme::mono(FONT);
        let k = theme::TEXT_HINT;
        let game = match (&self.games, chat.game_id) {
            (Some(Ok(games)), Some(id)) => games.iter().find(|g| game_number(g) == Some(id)).cloned(),
            _ => None,
        };
        let frame = egui::Frame::new()
            .fill(theme::BADGE_BG)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .corner_radius(theme::RADIUS)
            .inner_margin(Margin::symmetric(12, 8));
        frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0;
            match (game, chat.game_id) {
                (Some(game), _) => {
                    ui.horizontal(|ui| {
                        let (letter, color) = terminal::game_letter(&game);
                        let champion = match_view::champion_name(&game.me).to_lowercase();
                        let about = format!(" {} · {}", game.kda(), format::local_datetime(game.played_at));
                        let parts = [(champion.as_str(), theme::TEXT_MUTED), (" · ", k), (letter, color), (&about, theme::TEXT_MUTED)];
                        ui.label(job(&parts, &font));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if terminal::key_button(ui, "›", "игра", false).clicked() {
                                self.open_match = Some(game);
                            }
                        });
                    });
                }
                (None, Some(id)) => {
                    ui.label(job(&[(&format!("игра {id}"), theme::TEXT_MUTED)], &font));
                }
                (None, None) => {}
            }
            for (stage, text) in chat.messages() {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let (cell, _) = ui.allocate_exact_size(vec2(76.0, 18.0), Sense::hover());
                    ui.painter().text(cell.left_center(), egui::Align2::LEFT_CENTER, stage, font.clone(), k);
                    ui.add(egui::Label::new(RichText::new(text).font(font.clone()).color(theme::TEXT)).wrap());
                });
            }
        });
    }

    /// Таблица с прокруткой и курсором; `paint` рисует строку с этим номером.
    fn table(
        &mut self,
        ui: &mut egui::Ui,
        headers: &[&str],
        columns: &[f32],
        count: usize,
        height: f32,
        paint: impl Fn(&egui::Ui, Rect, usize, bool, bool),
    ) {
        let font = theme::mono(FONT);
        let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
        let painter = ui.painter();
        let mut x = head.left();
        for (index, title) in headers.iter().enumerate() {
            painter.text(pos2(x, head.center().y), egui::Align2::LEFT_CENTER, *title, font.clone(), theme::TEXT_HINT);
            x += columns.get(index).copied().unwrap_or(0.0);
        }
        painter.hline(head.x_range(), head.bottom() - 0.5, Stroke::new(1.0, theme::BORDER));

        // Строки вплотную: show_rows считает высоту строки вместе с этим промежутком.
        ui.spacing_mut().item_spacing.y = 0.0;
        let view_height = height.min(count as f32 * ROW_HEIGHT);
        let mut area = egui::ScrollArea::vertical()
            .id_salt(("profile_table", self.table == Table::Partners))
            .max_height(height)
            .min_scrolled_height(view_height)
            .auto_shrink([false, true]);
        if std::mem::take(&mut self.scroll_to_cursor) {
            area = area.vertical_scroll_offset(terminal::offset_to_cursor(self.cursor, self.offset, view_height));
        }
        let output = area.show_rows(ui, ROW_HEIGHT, count, |ui, range| {
            for index in range {
                let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::click());
                if response.clicked() {
                    self.cursor = index;
                }
                // Двойной щелчок — как Enter.
                if response.double_clicked() {
                    self.open_cursor = true;
                }
                paint(ui, rect, index, index == self.cursor, response.hovered());
            }
        });
        self.offset = output.state.clamped_offset().y;
    }
}

/// Тонкая линия-разделитель.
fn separator(ui: &mut egui::Ui) {
    ui.add_space(4.0);
    let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(line, 0, theme::BORDER);
    ui.add_space(4.0);
}

/// Заголовок: чей профиль, ранги и сгорание. Возвращает true — «закрыть».
fn header(ui: &mut egui::Ui, account: &Account, now: i64) -> bool {
    let mut close = false;
    let font = theme::mono(FONT);
    let k = theme::TEXT_HINT;
    ui.horizontal(|ui| {
        ui.label(RichText::new("профиль").font(theme::mono(15.0)).color(theme::TEXT).semibold());
        ui.label(RichText::new(account.riot_id.to_string()).font(font.clone()).color(theme::TEXT_MUTED));
        let mut about = account.region.label().to_lowercase();
        if let Some(cache) = &account.cache {
            about.push_str(&format!(" · ур. {}", cache.summoner_level));
        }
        ui.label(RichText::new(about).font(font.clone()).color(k));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            close = terminal::key_button(ui, "esc", "закрыть", false).clicked();
        });
    });
    let Some(cache) = &account.cache else {
        ui.label(job(&[("рангов ещё нет — закройте окно и нажмите r, чтобы обновить аккаунт", k)], &font));
        return close;
    };
    for (title, queue) in [("solo 5×5 ", Queue::Solo), ("flex 5×5 ", Queue::Flex)] {
        let Some(stats) = queue.stats(&cache.ranked) else {
            ui.label(job(&[(title, k), ("без ранга", theme::TEXT_MUTED)], &font));
            continue;
        };
        let rank = terminal::rank_text(stats);
        let record = match (stats.losses, stats.winrate()) {
            (Some(losses), Some(winrate)) => format!("   {}W {losses}L · {winrate:.0}%", stats.wins),
            _ => format!("   {}W · поражения скрыты", stats.wins),
        };
        let mut parts = vec![
            (title, k),
            (rank.as_str(), theme::tier_color(Some(stats.tier))),
            (record.as_str(), theme::TEXT_MUTED),
        ];
        // Алмаз и выше: когда ранг начнёт сгорать без игр (оценка по архиву).
        let decay = decay::of_account(account, queue, now).map(|d| (format!("   {}", d.label()), d));
        if let Some((text, decay)) = &decay {
            let color = if decay.is_urgent() {
                theme::RED_TEXT
            } else if decay.is_warning() {
                theme::AMBER_TEXT
            } else {
                k
            };
            parts.push((text.as_str(), color));
        }
        ui.label(job(&parts, &font));
    }
    close
}

/// «инвентарь чемпионов 75 · образов 56 · BE 12 415 · RP 0 · оранжевой эссенции 29».
fn inventory_line(ui: &mut egui::Ui, inventory: Option<&Option<Inventory>>) {
    let font = theme::mono(FONT);
    let k = theme::TEXT_HINT;
    let dot = (" · ", k);
    match inventory {
        None => {}
        Some(None) => {
            ui.label(job(
                &[("инвентарь ", k), ("появится, когда вы войдёте в этот аккаунт в клиенте League", k)],
                &font,
            ));
        }
        Some(Some(inventory)) => {
            // Числа с разрядами через пробел; отрицательных здесь не бывает.
            let number = |n: i64| match_view::number(n.clamp(0, i64::from(u32::MAX)) as u32);
            let champions = inventory.champions.to_string();
            let skins = inventory.skins.to_string();
            let (blue, orange, rp) = (number(inventory.blue_essence), number(inventory.orange_essence), number(inventory.rp));
            let seen = format!("на {}", format::relative_time(inventory.fetched_at));
            ui.label(job(
                &[
                    ("инвентарь ", k),
                    ("чемпионов ", k),
                    (&champions, theme::TEXT),
                    dot,
                    ("образов ", k),
                    (&skins, theme::TEXT),
                    dot,
                    ("синей эссенции ", k),
                    (&blue, theme::TEXT),
                    dot,
                    ("оранжевой ", k),
                    (&orange, theme::TEXT),
                    dot,
                    ("rp ", k),
                    (&rp, theme::TEXT),
                    dot,
                    (&seen, k),
                ],
                &font,
            ));
            // Честь и ограничения — отдельной строкой, ограничения красным.
            let mut standing: Vec<(String, egui::Color32)> = Vec::new();
            if let Some(honor) = inventory.honor_level {
                standing.push(("честь ".into(), k));
                let color = if honor < 2 { theme::RED_TEXT } else { theme::TEXT };
                standing.push((honor.to_string(), color));
            }
            let now = crate::storage::unix_now();
            let restrictions: Vec<_> = inventory.restrictions.iter().filter(|r| r.is_active(now)).collect();
            for restriction in &restrictions {
                if !standing.is_empty() {
                    standing.push((" · ".into(), k));
                }
                standing.push((restriction.label(now), theme::RED_TEXT));
            }
            if inventory.honor_level.is_some() && restrictions.is_empty() {
                standing.push((" · ограничений нет".into(), k));
            }
            if !standing.is_empty() {
                let parts: Vec<(&str, egui::Color32)> = standing.iter().map(|(t, c)| (t.as_str(), *c)).collect();
                ui.label(job(&parts, &font));
            }
        }
    }
}

/// Общий итог по играм и последние игры буквами.
fn summary(ui: &mut egui::Ui, games: &[MatchSummary]) {
    let font = theme::mono(FONT);
    let k = theme::TEXT_HINT;
    let dot = (" · ", k);
    let totals = Totals::of(games);

    let games_text = lobby::games_count(totals.games);
    let record = format!("{}W {}L", totals.wins, totals.losses());
    let winrate = totals.winrate().map(|w| (format!("{w:.0}%"), winrate_color(w)));
    let streak = profile::streak(games).filter(|(_, n)| *n >= 2).map(|(win, n)| {
        let (letter, color) = if win { ("W", theme::GREEN_TEXT) } else { ("L", theme::RED_TEXT) };
        (format!("серия {n}{letter}"), color)
    });
    let remakes = (totals.remakes > 0).then(|| format!("ремейков {}", totals.remakes));
    let mut line: Vec<(&str, egui::Color32)> = vec![(&games_text, theme::TEXT), dot, (&record, theme::TEXT)];
    if let Some((text, color)) = &winrate {
        line.extend([dot, (text.as_str(), *color)]);
    }
    if let Some((text, color)) = &streak {
        line.extend([dot, (text.as_str(), *color)]);
    }
    if let Some(text) = &remakes {
        line.extend([dot, (text.as_str(), k)]);
    }
    ui.label(job(&line, &font));

    // Средние: KDA и показатели в минуту (последние — только по играм, где они записаны).
    let ratio = totals.kda_ratio();
    let kda = format!("{ratio:.1}");
    let average = format!(" ({})", totals.average_kda());
    let length = match_view::duration(totals.average_secs());
    let optional = |value: Option<f32>, digits: usize| value.map_or("—".to_string(), |v| format!("{v:.digits$}"));
    let cs = optional(totals.cs_per_minute(), 1);
    let damage = optional(totals.damage_per_minute(), 0);
    let gold = optional(totals.gold_per_minute(), 0);
    let vision = optional(totals.vision_per_game(), 0);
    ui.label(job(
        &[
            ("kda ", k),
            (&kda, match_view::kda_color(ratio)),
            (&average, theme::TEXT_MUTED),
            dot,
            ("cs/мин ", k),
            (&cs, theme::TEXT),
            dot,
            ("урон/мин ", k),
            (&damage, theme::TEXT),
            dot,
            ("золото/мин ", k),
            (&gold, theme::TEXT),
            dot,
            ("обзор ", k),
            (&vision, theme::TEXT),
            dot,
            ("игра ", k),
            (&length, theme::TEXT),
        ],
        &font,
    ));

    // Роли: «мид 12 (58%) · бот 5 (40%)» — только игры, где позиция известна.
    let roles = profile::positions(games);
    if !roles.is_empty() {
        let texts: Vec<(String, String, egui::Color32)> = roles
            .iter()
            .map(|(position, totals)| {
                let name = match Position::from_lcu(position) {
                    Some(known) => known.label().to_lowercase(),
                    None => position.clone(),
                };
                let winrate = totals.winrate().unwrap_or(0.0);
                (format!("{name} {}", totals.games), format!(" {winrate:.0}%"), winrate_color(winrate))
            })
            .collect();
        let mut line: Vec<(&str, egui::Color32)> = vec![("роли ", k)];
        for (index, (name, winrate, color)) in texts.iter().enumerate() {
            if index > 0 {
                line.push(dot);
            }
            line.extend([(name.as_str(), theme::TEXT), (winrate.as_str(), *color)]);
        }
        ui.label(job(&line, &font));
    }

    // Последние игры: новые слева.
    let mut form: Vec<(&str, egui::Color32)> = vec![("форма ", k)];
    for game in games.iter().take(FORM_GAMES) {
        let (letter, color) = terminal::game_letter(game);
        form.extend([(letter, color), (" ", k)]);
    }
    form.push(("← новые слева", k));
    ui.label(job(&form, &font));
}

fn winrate_color(winrate: f32) -> egui::Color32 {
    if winrate >= 50.0 { theme::GREEN_TEXT } else { theme::RED_TEXT }
}

/// Название чемпиона, а если неизвестно — номер.
fn champion_name(champion: &ChampionStats) -> String {
    if champion.name.is_empty() {
        format!("чемпион #{}", champion.champion_id)
    } else {
        champion.name.to_lowercase()
    }
}

/// Строка чемпиона: «› экко  42  25-17  60% ██████░░░░  4.2  8.1/4.0/8.7  7.1  820  2 дн назад».
fn row(ui: &egui::Ui, rect: Rect, champion: &ChampionStats, is_cursor: bool, hovered: bool) {
    let painter = ui.painter_at(rect);
    if is_cursor {
        painter.rect_filled(rect, 0, theme::ACCENT);
    } else if hovered {
        painter.rect_filled(rect, 0, white(7));
    }
    // На курсор-строке весь текст тёмный — как выделение в терминале.
    let ink = |color| if is_cursor { theme::ON_ACCENT } else { color };
    let font = theme::mono(FONT);
    let totals = &champion.totals;
    let winrate = totals.winrate().unwrap_or(0.0);
    let filled = ((winrate / 100.0 * BAR_CELLS as f32).round() as usize).min(BAR_CELLS);
    let ratio = totals.kda_ratio();
    let optional = |value: Option<f32>, digits: usize| value.map_or("—".to_string(), |v| format!("{v:.digits$}"));

    let simple = |text: String, color| job(&[(&text, ink(color))], &font);
    let cells = [
        simple((if is_cursor { "›" } else { "" }).into(), theme::TEXT),
        simple(champion_name(champion), theme::TEXT),
        simple(totals.games.to_string(), theme::TEXT),
        simple(format!("{}-{}", totals.wins, totals.losses()), theme::TEXT_MUTED),
        job(
            &[
                (&format!("{winrate:>3.0}% "), ink(winrate_color(winrate))),
                (&"█".repeat(filled), ink(winrate_color(winrate))),
                (&"░".repeat(BAR_CELLS - filled), ink(theme::BORDER)),
            ],
            &font,
        ),
        simple(format!("{ratio:.1}"), match_view::kda_color(ratio)),
        simple(totals.average_kda(), theme::TEXT_MUTED),
        simple(optional(totals.cs_per_minute(), 1), theme::TEXT_MUTED),
        simple(optional(totals.damage_per_minute(), 0), theme::TEXT_MUTED),
        simple(format::relative_time(champion.last_played), theme::TEXT_HINT),
    ];
    let mut x = rect.left();
    for (index, mut cell) in cells.into_iter().enumerate() {
        let width = COLUMNS.get(index).copied().unwrap_or(rect.right() - x) - 8.0;
        cell.wrap = egui::text::TextWrapping::truncate_at_width(width.max(8.0));
        let galley = painter.layout_job(cell);
        painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT);
        x += COLUMNS.get(index).copied().unwrap_or(0.0);
    }
}

/// Номер игры без сервера: «RU_482113907» → 482113907.
fn game_number(game: &MatchSummary) -> Option<i64> {
    game.id.rsplit('_').next()?.parse().ok()
}

/// «1 сообщение», «3 сообщения», «6 сообщений».
fn messages_label(n: usize) -> String {
    let word = match (n % 10, n % 100) {
        (_, 11..=14) => "сообщений",
        (1, _) => "сообщение",
        (2..=4, _) => "сообщения",
        _ => "сообщений",
    };
    if n == 0 { "без сообщений".into() } else { format!("{n} {word}") }
}

/// Когда кончится наказание и действует ли оно ещё. Сколько игр осталось от «на 5 игр»,
/// карточка не говорит — это видно в строке ограничений наверху окна.
fn penalty_end(penalty: &Penalty, now: i64) -> (String, bool) {
    match penalty.until {
        Some(until) if until - now > 50 * 365 * DAY => ("навсегда".into(), true),
        Some(until) if until > now => (format!("ещё {}", ban::left(until - now, ["дн", "ч", "мин"], " ")), true),
        Some(until) => (format!("до {}", format::local_datetime(until)), false),
        None if penalty.games > 0 => (format!("на {}", lobby::games_count(penalty.games.min(9999) as u32)), false),
        None => ("срок неизвестен".into(), false),
    }
}

/// Строка наказания: «▾ ограничение чата  ещё 6 дн 4 ч · VERBAL_ABUSE  6 сообщений».
fn penalty_row(ui: &egui::Ui, rect: Rect, penalty: &Penalty, now: i64, open: bool, is_cursor: bool, hovered: bool) {
    let painter = ui.painter_at(rect);
    if is_cursor {
        painter.rect_filled(rect, 0, theme::ACCENT);
    } else if hovered {
        painter.rect_filled(rect, 0, white(7));
    }
    let ink = |color| if is_cursor { theme::ON_ACCENT } else { color };
    let font = theme::mono(FONT);
    let (end, active) = penalty_end(penalty, now);
    let reason = if penalty.reason.is_empty() { String::new() } else { format!(" · {}", penalty.reason) };
    let end_color = if active { theme::AMBER_TEXT } else { theme::TEXT_MUTED };
    let count = messages_label(penalty.messages_count());
    let count = painter.layout_job(job(&[(&count, ink(theme::TEXT_MUTED))], &font));
    let right = rect.right() - count.size().x - 8.0;
    let cells = [
        (0.0, job(&[(if open { "▾" } else { "▸" }, ink(theme::TEXT_HINT))], &font)),
        (16.0, job(&[(penalty.kind_text(), ink(theme::TEXT))], &font)),
        (206.0, job(&[(&end, ink(end_color)), (&reason, ink(theme::TEXT_HINT))], &font)),
    ];
    let ends = [rect.left() + 16.0, rect.left() + 198.0, right - 8.0];
    for ((x, mut cell), end) in cells.into_iter().zip(ends) {
        let x = rect.left() + x;
        cell.wrap = egui::text::TextWrapping::truncate_at_width((end - x).max(8.0));
        let galley = painter.layout_job(cell);
        painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT);
    }
    painter.galley(pos2(right, rect.center().y - count.size().y / 2.0), count, theme::TEXT);
}

/// Сообщения текстом — чтобы вставить, например, в обращение в поддержку.
fn messages_text(penalty: &Penalty) -> String {
    let mut lines = Vec::new();
    for chat in penalty.chats.iter().filter(|c| c.messages().next().is_some()) {
        lines.extend(chat.game_id.map(|id| format!("Игра {id}")));
        lines.extend(chat.messages().map(|(stage, text)| format!("[{stage}] {text}")));
    }
    lines.join("\n")
}

/// Строка напарника: «› Друг#RU1  14  9-5  64% ██████░░░░  3.9  7.2/4.1/8.8  вчера».
/// Показатели — самого аккаунта в играх с этим напарником.
fn partner_row(ui: &egui::Ui, rect: Rect, partner: &PartnerStats, is_cursor: bool, hovered: bool) {
    let painter = ui.painter_at(rect);
    if is_cursor {
        painter.rect_filled(rect, 0, theme::ACCENT);
    } else if hovered {
        painter.rect_filled(rect, 0, white(7));
    }
    let ink = |color| if is_cursor { theme::ON_ACCENT } else { color };
    let font = theme::mono(FONT);
    let totals = &partner.totals;
    let winrate = totals.winrate().unwrap_or(0.0);
    let filled = ((winrate / 100.0 * BAR_CELLS as f32).round() as usize).min(BAR_CELLS);
    let ratio = totals.kda_ratio();
    let simple = |text: String, color| job(&[(&text, ink(color))], &font);
    let cells = [
        simple((if is_cursor { "›" } else { "" }).into(), theme::TEXT),
        simple(partner.riot_id.to_string(), theme::TEXT),
        simple(totals.games.to_string(), theme::TEXT),
        simple(format!("{}-{}", totals.wins, totals.losses()), theme::TEXT_MUTED),
        job(
            &[
                (&format!("{winrate:>3.0}% "), ink(winrate_color(winrate))),
                (&"█".repeat(filled), ink(winrate_color(winrate))),
                (&"░".repeat(BAR_CELLS - filled), ink(theme::BORDER)),
            ],
            &font,
        ),
        simple(format!("{ratio:.1}"), match_view::kda_color(ratio)),
        simple(totals.average_kda(), theme::TEXT_MUTED),
        simple(format::relative_time(partner.last_played), theme::TEXT_HINT),
    ];
    let mut x = rect.left();
    for (index, mut cell) in cells.into_iter().enumerate() {
        let width = PARTNER_COLUMNS.get(index).copied().unwrap_or(rect.right() - x) - 8.0;
        cell.wrap = egui::text::TextWrapping::truncate_at_width(width.max(8.0));
        let galley = painter.layout_job(cell);
        painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT);
        x += PARTNER_COLUMNS.get(index).copied().unwrap_or(0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::RankedGame;
    use crate::riot::{Division, PlayerStats, RankedQueues, RankedStats, Region, RiotId, Tier};
    use crate::storage::CachedProfile;

    fn game(champion: i32, queue_id: i32, win: bool, days_ago: i64) -> MatchSummary {
        MatchSummary {
            id: format!("RU_{champion}_{queue_id}_{days_ago}"),
            win,
            remake: false,
            queue_id,
            played_at: unix_now() - days_ago * DAY,
            duration_secs: 1800,
            stats_version: crate::riot::models::MATCH_STATS_VERSION,
            me: PlayerStats {
                champion_id: champion,
                champion: format!("Чемпион {champion}"),
                kills: 5,
                deaths: 3,
                assists: 7,
                cs: 190,
                damage: 20_000,
                ..Default::default()
            },
        }
    }

    fn account() -> Account {
        let now = unix_now();
        Account {
            id: 1,
            riot_id: RiotId::parse("Name#RU1").unwrap(),
            region: Region::Ru,
            puuid: None,
            lcu_puuid: None,
            note: String::new(),
            tags: vec![],
            secret_ref: "ref".into(),
            has_login: false,
            has_password: false,
            ban: None,
            friend: false,
            created_at: 0,
            cache: Some(CachedProfile {
                profile_icon_id: 1,
                summoner_level: 300,
                ranked: RankedQueues {
                    solo: Some(RankedStats {
                        tier: Tier::Diamond,
                        division: Division::Two,
                        lp: 35,
                        wins: 40,
                        losses: Some(30),
                    }),
                    flex: None,
                },
                matches: None,
                fetched_at: now,
            }),
            history: vec![],
            archived_games: 0,
            ranked_games: vec![RankedGame {
                queue: Queue::Solo,
                started_at: now - 27 * DAY,
                ended_at: now - 27 * DAY + 1800,
                win: true,
            }],
        }
    }

    /// Один кадр egui без окна (1100×700) с этими событиями.
    fn frame(ctx: &egui::Context, view: &mut ProfileView, events: Vec<egui::Event>) -> bool {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1100.0, 700.0))),
            events,
            ..Default::default()
        };
        let account = account();
        let mut close = false;
        ctx.run_ui(input, |ui| close = view.show(ui.ctx(), true, &account))
            .drop_without_applying_deltas();
        close
    }

    fn press(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        }
    }

    #[test]
    fn period_and_queue_narrow_the_games() {
        let mut view = ProfileView::new(1);
        view.games = Some(Ok(vec![
            game(1, 420, true, 1),
            game(2, 440, true, 10),
            game(3, 450, false, 40),
            game(1, 420, false, 200),
        ]));
        let now = unix_now();
        assert_eq!(view.visible(now).len(), 4);
        view.period = Period::Month;
        assert_eq!(view.visible(now).len(), 2);
        view.period = Period::Quarter;
        assert_eq!(view.visible(now).len(), 3);
        view.filter = Filter::Solo;
        assert_eq!(view.visible(now).len(), 1);
        view.period = Period::All;
        assert_eq!(view.visible(now).len(), 2);
    }

    /// «20 игр» — последние 20 игр выбранной очереди, а не 20 игр вообще.
    #[test]
    fn last_games_count_after_the_queue_filter() {
        let mut view = ProfileView::new(1);
        // Новые первыми: чередуем solo/duo и ARAM.
        let games = (0..60).map(|i| game(i, if i % 2 == 0 { 420 } else { 450 }, true, i64::from(i))).collect();
        view.games = Some(Ok(games));
        let now = unix_now();
        view.period = Period::Last20;
        assert_eq!(view.visible(now).len(), 20);
        view.period = Period::Last50;
        assert_eq!(view.visible(now).len(), 50);
        view.filter = Filter::Solo;
        assert_eq!(view.visible(now).len(), 30, "solo/duo всего 30 — берём все");
        view.period = Period::Last20;
        let visible = view.visible(now);
        assert_eq!(visible.len(), 20);
        assert!(visible.iter().all(|g| g.queue_id == 420));
        assert_eq!(visible[0].me.champion_id, 0, "самые новые");
    }

    /// Тренировки и свои игры в профиль не попадают: «20 игр» — это двадцать настоящих.
    #[test]
    fn practice_games_are_left_out() {
        let mut view = ProfileView::new(1);
        // Через одну — ARAM и тренировка.
        let games = (0..60).map(|i| game(i, if i % 2 == 0 { 450 } else { 3140 }, true, i64::from(i))).collect();
        view.games = Some(Ok(games));
        let now = unix_now();
        for filter in [Filter::All, Filter::Other] {
            view.filter = filter;
            view.period = Period::Last20;
            assert_eq!(view.visible(now).len(), 20);
            view.period = Period::All;
            assert_eq!(view.visible(now).len(), 30);
        }
    }

    /// Окно рисуется во всех состояниях; клавиши переключают очередь, период, сортировку
    /// и двигают курсор, список прокручивается за ним.
    #[test]
    fn keys_switch_views_and_move_the_cursor() {
        let ctx = egui::Context::default();
        let mut view = ProfileView::new(1);
        assert!(!frame(&ctx, &mut view, vec![]), "пока грузится — окно открыто");
        view.games = Some(Err(AppError::AccountMissing));
        view.inventory = Some(None);
        frame(&ctx, &mut view, vec![]);
        view.inventory = Some(Some(Inventory {
            champions: 75,
            skins: 56,
            blue_essence: 12_415,
            orange_essence: 29,
            rp: 0,
            fetched_at: unix_now(),
            honor_level: Some(3),
            restrictions: vec![crate::riot::Restriction {
                kind: crate::riot::RestrictionKind::Chat,
                games_left: 4,
                until: 0,
            }],
            ..Inventory::default()
        }));
        // 40 чемпионов по одной игре.
        view.games = Some(Ok((0..40).map(|i| game(i, 420, i % 2 == 0, i64::from(i))).collect()));
        frame(&ctx, &mut view, vec![]);
        for _ in 0..30 {
            frame(&ctx, &mut view, vec![press(egui::Key::ArrowDown)]);
        }
        assert_eq!(view.cursor, 30);
        assert!(view.offset > 0.0, "список прокрутился вслед за курсором");
        frame(&ctx, &mut view, vec![press(egui::Key::End)]);
        assert_eq!(view.cursor, 39);

        frame(&ctx, &mut view, vec![press(egui::Key::Tab)]);
        assert_eq!((view.filter, view.cursor), (Filter::Solo, 0));
        frame(&ctx, &mut view, vec![press(egui::Key::ArrowLeft)]);
        assert_eq!(view.period, Period::Quarter, "← от «всё время» — на 90 дней");
        frame(&ctx, &mut view, vec![press(egui::Key::ArrowRight)]);
        assert_eq!(view.period, Period::All);
        frame(&ctx, &mut view, vec![press(egui::Key::S)]);
        assert_eq!(view.sort, ChampionSort::Winrate);
        // Период без игр — подсказка вместо таблицы, без паники.
        view.filter = Filter::Flex;
        frame(&ctx, &mut view, vec![]);

        assert!(frame(&ctx, &mut view, vec![press(egui::Key::Escape)]), "Esc закрывает окно");
    }

    /// n переключает на напарников; окно рисуется, пока они грузятся, при ошибке, без
    /// напарников и с ними; курсор ходит по напарникам.
    #[test]
    fn partners_table_switches_and_moves_the_cursor() {
        let ctx = egui::Context::default();
        let mut view = ProfileView::new(1);
        view.games = Some(Ok((0..6).map(|i| game(1, 420, i % 2 == 0, i)).collect()));
        frame(&ctx, &mut view, vec![press(egui::Key::N)]);
        assert_eq!(view.table, Table::Partners);
        view.teammates = Some(Err(AppError::AccountMissing));
        frame(&ctx, &mut view, vec![]);
        view.teammates = Some(Ok(HashMap::new()));
        frame(&ctx, &mut view, vec![]);

        let games = view.visible(unix_now()).into_iter().cloned().collect::<Vec<_>>();
        let id = |s: &str| RiotId::parse(s).unwrap();
        // Друг — во всех шести играх, второй — в трёх, случайный — в одной.
        let teammates: HashMap<String, Vec<RiotId>> = games
            .iter()
            .enumerate()
            .map(|(i, g)| {
                let mut list = vec![id("Friend#RU1")];
                if i < 3 {
                    list.push(id("Second#RU1"));
                }
                if i == 5 {
                    list.push(id("Random#RU1"));
                }
                (g.id.clone(), list)
            })
            .collect();
        view.teammates = Some(Ok(teammates));
        assert_eq!(view.partners(&games).len(), 2);
        frame(&ctx, &mut view, vec![press(egui::Key::ArrowDown)]);
        frame(&ctx, &mut view, vec![press(egui::Key::ArrowDown)]);
        assert_eq!(view.cursor, 1, "курсор упирается в последнего напарника");
        frame(&ctx, &mut view, vec![press(egui::Key::N)]);
        assert_eq!((view.table, view.cursor), (Table::Penalties, 0));
        frame(&ctx, &mut view, vec![press(egui::Key::N)]);
        assert_eq!((view.table, view.cursor), (Table::Champions, 0));
    }

    /// Наказания рисуются без архива игр, пустые и с карточками; Enter раскрывает строку
    /// под курсором.
    #[test]
    fn penalties_open_with_enter() {
        let ctx = egui::Context::default();
        let mut view = ProfileView::new(1);
        view.table = Table::Penalties;
        frame(&ctx, &mut view, vec![]);
        view.penalties = Some(vec![]);
        frame(&ctx, &mut view, vec![]);

        let games = [game(1, 420, false, 1)];
        let mut view = ProfileView::debug_penalties(1, &games);
        view.games = Some(Ok(games.to_vec()));
        frame(&ctx, &mut view, vec![]);
        assert_eq!(view.open_penalty, Some(0), "новая карточка сразу раскрыта");
        frame(&ctx, &mut view, vec![press(egui::Key::ArrowDown)]);
        frame(&ctx, &mut view, vec![press(egui::Key::Enter)]);
        assert_eq!((view.cursor, view.open_penalty), (1, Some(1)));
        frame(&ctx, &mut view, vec![press(egui::Key::Enter)]);
        assert_eq!(view.open_penalty, None);
        assert_eq!(view.penalties.as_ref().map(Vec::len), Some(2), "список на месте после кадра");
    }

    #[test]
    fn penalty_texts() {
        let now = unix_now();
        let with = |until, games| Penalty { until, games, ..Penalty::default() };
        assert_eq!(penalty_end(&with(Some(now + 6 * DAY + 4 * 3600), 0), now), ("ещё 6 дн 4 ч".into(), true));
        assert!(!penalty_end(&with(Some(now - 1), 0), now).1);
        assert_eq!(penalty_end(&with(None, 5), now), ("на 5 игр".into(), false));
        assert_eq!(penalty_end(&with(Some(32_503_723_200), 0), now), ("навсегда".into(), true));
        assert_eq!([0, 1, 3, 6, 12, 21].map(messages_label).join(", "),
            "без сообщений, 1 сообщение, 3 сообщения, 6 сообщений, 12 сообщений, 21 сообщение");
        let chat = GameChat { game_id: Some(7), during: vec!["раз".into()], ..GameChat::default() };
        assert_eq!(messages_text(&Penalty { chats: vec![chat], ..Penalty::default() }), "Игра 7\n[в игре] раз");
    }
}
