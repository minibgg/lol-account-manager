//! Автобан и клавиши заклинаний на вкладке «Лобби» (решает всё draft.rs, здесь — только вид).
//!
//! Пока игры нет, на вкладке вся настройка: слева — кого банить на каждой роли, справа — какое
//! заклинание на какой клавише. Когда игра нашлась, от неё остаются две строки над командой:
//! что программа делает прямо сейчас и кнопка «отменить». «Изменить» разворачивает настройку
//! под ними.

use std::time::{Duration, Instant};

use eframe::egui::text::TextWrapping;
use eframe::egui::{
    self, Align, Align2, CursorIcon, Key, Label, Layout, Margin, Modifiers, Rect, Response, RichText, Sense, Stroke, Ui,
    UiBuilder, pos2, vec2,
};

use crate::draft::{
    BanMoment, BanSlot, BanStatus, Champion, DraftSettings, DraftState, MAX_BANS, QueueBans, SPELLS, SpellKey, SpellNote,
    SpellRule, SpellStatus, Taken, spell_name,
};
use crate::error::AppError;
use crate::lobby::LobbyPhase;
use crate::messages::Command;
use crate::ui::command::swap_layout;
use crate::ui::lobby_view::{Part, colored, lane_name};
use crate::ui::terminal::{FONT, ROW_HEIGHT};
use crate::ui::theme::{self, alpha, white};
use crate::ui::widgets::{Button, Icon, IconButton, Segment, segmented, spinner, toggle_chip};

/// Правая колонка: клавиши заклинаний, а пока составляют список — чемпионы.
const SIDE_WIDTH: f32 = 330.0;
const COLUMN_GAP: f32 = 32.0;
/// Отступ текста от края строки.
const INSET: f32 = 10.0;
/// Колонка с названием роли.
const ROLE_WIDTH: f32 = 92.0;
/// Подписи «когда» и «в играх».
const OPTION_WIDTH: f32 = 84.0;
/// Колонки справа от заклинания: клавиша, «важнее», «убрать».
const KEY_WIDTH: f32 = 92.0;
const ICON_WIDTH: f32 = 28.0;
/// Подписи двух строк над командой и высота этих строк.
const LABEL_WIDTH: f32 = 104.0;
const STRIP_ROW: f32 = 28.0;
/// Промежуток между блоками вкладки.
const BLOCK_GAP: f32 = 14.0;
/// Сколько клеток в полоске отсчёта — как в полоске LP.
const BAR_CELLS: usize = 20;
/// Насколько видна выключенная половина настройки.
const OFF_OPACITY: f32 = 0.45;
/// Высота списка чемпионов и его строки.
const FOUND_HEIGHT: f32 = 132.0;
const FOUND_ROW: f32 = 24.0;
/// Промежуток между кусочками одной строки.
const GAP: &str = "  ";

/// Две строки над командой и сама настройка. Команды фоновому потоку копятся здесь же, их
/// забирает окно (см. [`Self::take_commands`]).
#[derive(Default)]
pub struct DraftPanel {
    settings: DraftSettings,
    state: DraftState,
    champions: Champions,
    phase: LobbyPhase,
    /// Настройка развёрнута под двумя строками.
    open: bool,
    /// Чей список сейчас составляют.
    picker: Option<Picker>,
    /// Нажали «ещё заклинание».
    adding_spell: bool,
    commands: Vec<Command>,
}

/// Список чемпионов: просим один раз, когда вкладку впервые открыли.
#[derive(Default)]
enum Champions {
    #[default]
    NotAsked,
    Loading,
    Failed(String),
    Ready(Vec<Champion>),
}

/// Открытый список «кого банить».
struct Picker {
    slot: BanSlot,
    query: String,
    /// Поставить курсор в поле поиска: щелчок по списку его уводит, а дальше снова печатать.
    focus: bool,
}

/// Кнопка в строке над командой.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Click {
    EnableBan,
    EnableSpells,
    /// «Изменить» / «свернуть».
    Edit,
    /// «Отменить», «без автобана» (`true`) или «вернуть» (`false`).
    Skip(bool),
}

/// Строка над командой: «автобан   дрейвен ███░░░ через 3 с  в клиенте уже стоит   [отменить]».
struct StripLine {
    label: &'static str,
    text: Vec<Part>,
    button: Option<(&'static str, Click)>,
}

/// Две строки над командой нужны, пока игра собирается; в самой игре банить уже поздно.
fn has_strip(phase: LobbyPhase) -> bool {
    matches!(phase, LobbyPhase::Party | LobbyPhase::Queue | LobbyPhase::ChampSelect)
}

impl DraftPanel {
    pub fn set_settings(&mut self, settings: DraftSettings) {
        self.settings = settings;
    }

    pub fn set_state(&mut self, state: DraftState) {
        self.state = state;
    }

    pub fn set_champions(&mut self, result: Result<Vec<Champion>, AppError>) {
        self.champions = match result {
            Ok(list) => Champions::Ready(list),
            Err(error) => Champions::Failed(error.to_string()),
        };
    }

    /// Составляют список чемпионов или выбирают заклинание: клавиши сейчас — их, а не окна.
    pub fn is_picking(&self) -> bool {
        self.picker.is_some() || self.adding_spell
    }

    fn stop_picking(&mut self) {
        self.picker = None;
        self.adding_spell = false;
    }

    pub fn take_commands(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.commands)
    }

    /// Две строки над командой и, если её развернули, настройка под ними. Вызывается на каждом
    /// кадре вкладки; когда строки не нужны, ничего не рисует.
    pub fn show_strip(&mut self, ui: &mut Ui, phase: LobbyPhase, queue_id: i32) {
        self.enter(phase);
        if !has_strip(phase) {
            return;
        }
        let mut clicked = None;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            for line in self.strip(queue_id, Instant::now()) {
                clicked = strip_line(ui, &line).or(clicked);
            }
        });
        if matches!(self.state.ban, Some(BanStatus::Waiting { .. })) {
            ui.ctx().request_repaint_after(Duration::from_millis(100)); // обратный отсчёт
        }
        if let Some(click) = clicked {
            self.click(click);
        }
        if self.open {
            ui.add_space(BLOCK_GAP);
            self.setup(ui);
        }
        ui.add_space(BLOCK_GAP);
    }

    /// Вся настройка — когда игры нет и место на вкладке свободно.
    pub fn show_idle(&mut self, ui: &mut Ui, phase: LobbyPhase) {
        if !has_strip(phase) {
            ui.add_space(BLOCK_GAP);
            self.setup(ui);
        }
    }

    /// Вкладка на экране: просим список чемпионов, если его ещё нет, и сворачиваем настройку,
    /// когда игра нашлась или закончилась.
    fn enter(&mut self, phase: LobbyPhase) {
        if matches!(self.champions, Champions::NotAsked) {
            self.load_champions();
        }
        let picking = phase == LobbyPhase::ChampSelect && self.phase != phase;
        if picking || has_strip(phase) != has_strip(self.phase) {
            self.open = false;
            self.stop_picking();
        }
        self.phase = phase;
    }

    fn load_champions(&mut self) {
        self.champions = Champions::Loading;
        self.commands.push(Command::LoadChampions);
    }

    fn save(&mut self) {
        self.commands.push(Command::SetDraft(Box::new(self.settings.clone())));
    }

    fn click(&mut self, click: Click) {
        match click {
            Click::EnableBan => {
                self.settings.ban.enabled = true;
                // Банить пока некого — сразу показываем, где это выбрать.
                self.open |= self.settings.ban.is_empty();
                self.save();
            }
            Click::EnableSpells => {
                self.settings.spells.enabled = true;
                self.open |= self.settings.spells.rules.is_empty();
                self.save();
            }
            Click::Edit => {
                self.open = !self.open;
                self.stop_picking();
            }
            Click::Skip(skip) => self.commands.push(Command::SkipBan(skip)),
        }
    }

    // ----- Две строки над командой ----------------------------------------------------

    fn strip(&self, queue_id: i32, now: Instant) -> [StripLine; 2] {
        let edit = (if self.open { "свернуть" } else { "изменить" }, Click::Edit);
        let (ban, own) = self.ban_line(queue_id, now);
        // «Изменить» — одна на обе строки: у автобана, а если место занято — у заклинаний.
        let spells_on = self.settings.spells.enabled;
        let spells_button = match own {
            Some(_) if spells_on || self.open => Some(edit),
            None if spells_on => None,
            _ => Some(("включить", Click::EnableSpells)),
        };
        [
            StripLine { label: "автобан", text: ban, button: own.or(Some(edit)) },
            StripLine { label: "заклинания", text: self.spell_line(), button: spells_button },
        ]
    }

    /// Что делает автобан, и своя кнопка строки, если она нужна.
    fn ban_line(&self, queue_id: i32, now: Instant) -> (Vec<Part>, Option<(&'static str, Click)>) {
        let ban = &self.settings.ban;
        if !ban.enabled {
            return (muted("выключен"), Some(("включить", Click::EnableBan)));
        }
        let status = self.state.ban.as_ref().filter(|_| self.phase == LobbyPhase::ChampSelect);
        let Some(status) = status else {
            // Баны ещё впереди: кого забаним — или почему не будем.
            let text = match ban.in_queue(queue_id) {
                QueueBans::Off => muted(QUEUE_OFF),
                QueueBans::Unknown if queue_id > 0 => muted(NO_BANS),
                _ => self.ban_summary(),
            };
            return (text, None);
        };

        let (text, color) = match status {
            BanStatus::Ahead { champion, instead_of } => {
                let note = self.instead(*instead_of).map_or(("баны ещё не начались".into(), theme::TEXT_MUTED), amber);
                let text = vec![(self.name(*champion), theme::TEXT), gap(), note];
                return (text, Some(("без автобана", Click::Skip(true))));
            }
            BanStatus::Waiting { champion, instead_of, from, until } => {
                let left = until.saturating_duration_since(now).as_secs_f32();
                let whole = until.saturating_duration_since(*from).as_secs_f32();
                let done = if whole > 0.0 { 1.0 - left / whole } else { 1.0 };
                let filled = ((done * BAR_CELLS as f32) as usize).min(BAR_CELLS);
                let time = if left > 0.0 { format!(" через {:.0} с", left.ceil()) } else { " подтверждаю…".into() };
                let note = self.instead(*instead_of).map_or(("в клиенте уже стоит".into(), theme::TEXT_MUTED), amber);
                let text = vec![
                    (self.name(*champion), theme::TEXT),
                    gap(),
                    ("█".repeat(filled), theme::ACCENT),
                    ("░".repeat(BAR_CELLS - filled), theme::BORDER),
                    (time, theme::TEXT),
                    gap(),
                    note,
                ];
                return (text, Some(("отменить", Click::Skip(true))));
            }
            BanStatus::Skipped => {
                return (muted("в этой игре без автобана"), Some(("вернуть", Click::Skip(false))));
            }
            BanStatus::Done { champion: Some(id), instead_of } => {
                let instead = self.instead(*instead_of).map_or(String::new(), |why| format!(" · {why}"));
                let done = (format!("✓ {}", self.name(*id)), theme::GREEN_TEXT);
                return (vec![done, gap(), (format!("бан сделан{instead}"), theme::TEXT_MUTED)], None);
            }
            BanStatus::Yours(champion) => {
                let name = champion.map_or_else(|| "никого".into(), |id| self.name(id));
                let note = ("выбрали вы — подтвердите сами".into(), theme::TEXT_MUTED);
                return (vec![(name, theme::TEXT), gap(), note], None);
            }
            BanStatus::Done { champion: None, .. } => ("бан пропущен".into(), theme::TEXT_MUTED),
            BanStatus::RoleOff(role) => (format!("на роли «{}» без автобана", lane_name(*role)), theme::TEXT_MUTED),
            BanStatus::QueueOff => (QUEUE_OFF.into(), theme::TEXT_MUTED),
            BanStatus::NoBans => (NO_BANS.into(), theme::TEXT_MUTED),
            BanStatus::NoList(Some(role)) => {
                amber(format!("для роли «{}» никто не выбран — баните сами", lane_name(*role)))
            }
            BanStatus::NoList(None) => amber("никто не выбран — баните сами".into()),
            BanStatus::AllTaken => amber("! все из списка заняты — выберите бан в клиенте сами".into()),
            BanStatus::Refused => amber("! клиент не принял бан — забаньте сами".into()),
        };
        (vec![(text, color)], None)
    }

    /// Почему банят не того, кто в списке первый: «дрейвен уже у союзника».
    fn instead(&self, instead_of: Option<(i32, Taken)>) -> Option<String> {
        let (id, why) = instead_of?;
        let why = match why {
            Taken::Banned => "уже в банах",
            Taken::Ally => "уже у союзника",
            Taken::Mine => "уже у вас",
            Taken::Enemy => "уже у соперника",
            Taken::Refused => "не банится",
        };
        Some(format!("{} {why}", self.name(id)))
    }

    /// «мид ясуо › зед · бот дрейвен › самира · остальные юми».
    fn ban_summary(&self) -> Vec<Part> {
        let ban = &self.settings.ban;
        let mut parts = Vec::new();
        let mut roles = 0;
        for slot in BanSlot::ALL {
            let BanSlot::Role(role) = slot else { continue };
            let list = ban.list(slot);
            if !list.by_hand && list.champions.is_empty() {
                continue;
            }
            roles += 1;
            if !parts.is_empty() {
                parts.extend(muted(" · "));
            }
            parts.extend(muted(format!("{} ", lane_name(role))));
            parts.extend(if list.by_hand { muted(BY_HAND) } else { self.names(&list.champions) });
        }
        let any = &ban.any.champions;
        let rest = match roles {
            0 => "на любой роли ",
            // Все роли заняты: общий список остаётся только запасным.
            5 if any.is_empty() => return parts,
            5 => " · в запасе ",
            _ => " · остальные ",
        };
        parts.extend(muted(rest));
        parts.extend(if any.is_empty() { muted("никого") } else { self.names(any) });
        parts
    }

    fn spell_line(&self) -> Vec<Part> {
        let keys = &self.settings.spells;
        if !keys.enabled {
            return muted("выключены");
        }
        let status = self.state.spells.filter(|_| self.phase == LobbyPhase::ChampSelect);
        let Some(SpellStatus { d, f, note }) = status else {
            let mut parts = Vec::new();
            for rule in &keys.rules {
                if !parts.is_empty() {
                    parts.extend(muted(" · "));
                }
                parts.push((spell_name(rule.spell).to_string(), theme::TEXT));
                parts.extend(muted(format!(" на {}", rule.key.label())));
            }
            return if parts.is_empty() { muted("ни одного не выбрано") } else { parts };
        };
        let (note, color) = match note {
            SpellNote::Reversed => ("стоят наоборот", theme::AMBER_TEXT),
            SpellNote::Swapped => ("✓ поменял местами", theme::GREEN_TEXT),
            SpellNote::InPlace => ("✓ уже на своих местах", theme::GREEN_TEXT),
            SpellNote::NoRule => ("правил для них нет, не трогаю", theme::TEXT_MUTED),
            SpellNote::Refused => ("стоят наоборот, клиент не даёт поменять", theme::AMBER_TEXT),
        };
        let spell = |id| (spell_name(id).to_string(), theme::TEXT);
        let key = |text: &str| (text.to_string(), theme::TEXT_MUTED);
        vec![key("D "), spell(d), key("   F "), spell(f), gap(), (note.to_string(), color)]
    }

    /// «дрейвен». Пока список чемпионов не загрузился — «№119».
    fn name(&self, id: i32) -> String {
        match &self.champions {
            Champions::Ready(list) => list.iter().find(|c| c.id == id).map(|c| c.name.clone()),
            _ => None,
        }
        .unwrap_or_else(|| format!("№{id}"))
    }

    /// «дрейвен › самира».
    fn names(&self, ids: &[i32]) -> Vec<Part> {
        let mut parts = Vec::new();
        for id in ids {
            if !parts.is_empty() {
                parts.extend(muted(" › "));
            }
            parts.push((self.name(*id), theme::TEXT));
        }
        parts
    }

    // ----- Настройка ------------------------------------------------------------------

    fn setup(&mut self, ui: &mut Ui) {
        if self.is_picking() && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.stop_picking();
        }
        let adding_spell = self.adding_spell;
        let before = self.settings.clone();
        let left = (ui.available_width() - COLUMN_GAP - SIDE_WIDTH).max(0.0);
        let columns = ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = COLUMN_GAP;
            column(ui, left, |ui| self.ban_setup(ui));
            column(ui, SIDE_WIDTH, |ui| match self.picker.take() {
                Some(picker) => self.picker = self.show_picker(ui, picker),
                None => self.spell_setup(ui),
            });
        });
        if columns.response.clicked_elsewhere() {
            self.picker = None;
        }
        // Заклинание выбирают одним щелчком; щёлкнули не по нему — значит, передумали.
        if adding_spell && ui.input(|i| i.pointer.any_click()) {
            self.adding_spell = false;
        }
        if self.settings != before {
            self.save();
        }
    }

    /// Левая половина: кого банить на каждой роли, когда и в каких играх.
    fn ban_setup(&mut self, ui: &mut Ui) {
        checkbox(ui, &mut self.settings.ban.enabled, "автобан");
        ui.add_space(8.0);
        if !self.settings.ban.enabled {
            ui.multiply_opacity(OFF_OPACITY);
        }
        table_head(ui, &[(INSET, "роль"), (INSET + ROLE_WIDTH, "кого банить — первый свободный слева")]);
        for slot in BanSlot::ALL {
            self.role_row(ui, slot);
        }

        let ban = &mut self.settings.ban;
        ui.add_space(12.0);
        option(ui, "когда", |ui| {
            let moments = [
                Segment::new(BanMoment::AtOnce, "сразу"),
                Segment::new(BanMoment::AfterPause, "через 5 с"),
                Segment::new(BanMoment::AtEnd, "под конец"),
            ];
            segmented(ui, "ban_moment", &mut ban.moment, &moments, 26.0);
        });
        ui.add_space(6.0);
        option(ui, "в играх", |ui| {
            toggle_chip(ui, &mut ban.ranked, "ранговые");
            toggle_chip(ui, &mut ban.normal, "обычные");
            toggle_chip(ui, &mut ban.arena, "арена");
            toggle_chip(ui, &mut ban.clash, "clash");
        });
        ui.add_space(8.0);
        note(ui, moment_note(ban.moment));
    }

    /// «бот   дрейвен › самира   изменить» — щелчок открывает список справа.
    fn role_row(&mut self, ui: &mut Ui, slot: BanSlot) {
        let open = self.picker.as_ref().is_some_and(|picker| picker.slot == slot);
        let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::click());
        let response = response.on_hover_cursor(CursorIcon::PointingHand);
        if response.clicked() {
            self.picker = (!open).then(|| Picker { slot, query: String::new(), focus: true });
        }

        let painter = ui.painter();
        if open {
            painter.rect_filled(rect, 0, alpha(theme::ACCENT, 33));
            painter.rect_filled(Rect::from_min_size(rect.min, vec2(3.0, rect.height())), 0, theme::ACCENT);
        } else if response.hovered() {
            painter.rect_filled(rect, 0, white(8));
        }
        let middle = rect.center().y;
        let name = pos2(rect.left() + INSET, middle);
        painter.text(name, Align2::LEFT_CENTER, slot_name(slot), theme::mono(FONT), theme::TEXT_MUTED);
        let list = self.settings.ban.list(slot);
        let action = if open {
            ""
        } else if list.by_hand || list.champions.is_empty() {
            "выбрать"
        } else {
            "изменить"
        };
        let right = pos2(rect.right() - INSET, middle);
        let action = painter.text(right, Align2::RIGHT_CENTER, action, theme::mono(11.5), theme::TEXT_MUTED);
        let left = rect.left() + INSET + ROLE_WIDTH;
        paint_line(ui, left, middle, action.left() - 8.0 - left, &self.role_list(slot));
    }

    /// Кого банить на этой роли: «дрейвен › самира», «как на любой: юми», «никого».
    fn role_list(&self, slot: BanSlot) -> Vec<Part> {
        let list = self.settings.ban.list(slot);
        let any = &self.settings.ban.any.champions;
        if list.by_hand {
            muted(BY_HAND)
        } else if !list.champions.is_empty() {
            self.names(&list.champions)
        } else if slot == BanSlot::Any || any.is_empty() {
            muted("никого")
        } else {
            let names: Vec<String> = any.iter().map(|id| self.name(*id)).collect();
            muted(format!("как на любой: {}", names.join(" › ")))
        }
    }

    /// Правая половина: какое заклинание на какой клавише.
    fn spell_setup(&mut self, ui: &mut Ui) {
        let keys = &mut self.settings.spells;
        checkbox(ui, &mut keys.enabled, "заклинания на своих клавишах");
        ui.add_space(8.0);
        if !keys.enabled {
            ui.multiply_opacity(OFF_OPACITY);
        }
        let key_column = ui.available_width() - KEY_WIDTH - ICON_WIDTH * 2.0;
        table_head(ui, &[(INSET, "заклинание"), (key_column, "клавиша")]);

        let mut change = None;
        for (index, rule) in keys.rules.iter_mut().enumerate() {
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
            paint_line(ui, rect.left() + INSET, rect.center().y, key_column - INSET, &[plain(spell_name(rule.spell))]);
            let spot = Rect::from_min_max(pos2(rect.left() + key_column, rect.top()), rect.max);
            place(ui, spot, |ui| {
                let keys = [SpellKey::D, SpellKey::F].map(|key| Segment::new(key, key.label()));
                segmented(ui, &format!("spell_{}", rule.spell), &mut rule.key, &keys, 26.0);
            });
            change = move_or_remove(ui, rect, index, "важнее").or(change);
        }
        if let Some(change) = change {
            change.apply(&mut keys.rules);
        }

        let more: Vec<_> = SPELLS.iter().filter(|(id, _, _)| keys.rules.iter().all(|rule| rule.spell != *id)).collect();
        if self.adding_spell {
            ui.add_space(8.0);
            indented(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                    for (id, name, _) in more {
                        if toggle_chip(ui, &mut false, name).clicked() {
                            keys.rules.push(SpellRule { spell: *id, key: SpellKey::D });
                        }
                    }
                });
            });
            ui.add_space(4.0);
        } else if !more.is_empty() {
            let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::click());
            let response = response.on_hover_cursor(CursorIcon::PointingHand);
            if response.hovered() {
                ui.painter().rect_filled(rect, 0, white(8));
            }
            let text = &muted("+ ещё заклинание");
            paint_line(ui, rect.left() + INSET, rect.center().y, rect.width() - INSET, text);
            self.adding_spell = response.clicked();
        }
        ui.add_space(12.0);
        note(
            ui,
            "Запоминает этот компьютер, а не аккаунт: кто бы ни играл на аккаунте до вас, у вас клавиши свои. \
             Если двум заклинаниям нужна одна клавиша, главнее верхнее.",
        );
    }

    /// Список одной роли: кто в нём, поиск и все остальные чемпионы. `None` — закрыли.
    fn show_picker(&mut self, ui: &mut Ui, mut picker: Picker) -> Option<Picker> {
        let mut close = false;
        let frame = egui::Frame::new()
            .fill(egui::Color32::from_rgb(0x15, 0x18, 0x1E))
            .stroke(Stroke::new(1.0, egui::Color32::from_rgb(0x2A, 0x2F, 0x37)))
            .corner_radius(theme::RADIUS)
            .inner_margin(Margin { left: 12, right: 12, top: 10, bottom: 12 });
        frame.show(ui, |ui| {
            let slot = picker.slot;
            let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
            let title = if slot == BanSlot::Any { "любая роль".to_string() } else { slot_name(slot) };
            let title = [(title, theme::ACCENT_TEXT), (" — кого банить".into(), theme::TEXT_MUTED)];
            paint_line(ui, head.left(), head.center().y, head.width() - ICON_WIDTH, &title);
            let corner = Rect::from_min_max(pos2(head.right() - 24.0, head.top()), head.max);
            close = place(ui, corner, |ui| ui.add(IconButton::new(Icon::Close).size(24.0)).on_hover_text("закрыть").clicked());

            ui.add_space(8.0);
            self.show_chosen(ui, &mut picker);
            ui.add_space(8.0);
            if self.settings.ban.list(slot).champions.len() >= MAX_BANS {
                note(ui, "Больше пяти не нужно: до шестого дело не дойдёт.");
            } else {
                self.show_found(ui, &mut picker);
            }
            if slot != BanSlot::Any {
                ui.add_space(8.0);
                let by_hand = &mut self.settings.ban.list_mut(slot).by_hand;
                if checkbox(ui, by_hand, "на этой роли без автобана").clicked() {
                    picker.focus = true;
                }
            }
        });
        (!close).then_some(picker)
    }

    /// Кто уже в списке: «1 дрейвен  × », «2 самира  ↑ ×».
    fn show_chosen(&mut self, ui: &mut Ui, picker: &mut Picker) {
        let list = self.settings.ban.list(picker.slot);
        let chosen = &list.champions;
        if chosen.is_empty() {
            let spare = picker.slot != BanSlot::Any && !list.by_hand && !self.settings.ban.any.champions.is_empty();
            let text = if spare { "пусто: будет как на любой роли" } else { "пусто: баните сами" };
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::hover());
            paint_line(ui, rect.left(), rect.center().y, rect.width(), &muted(text));
            return;
        }
        let mut change = None;
        for (index, id) in chosen.iter().enumerate() {
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::hover());
            let number = [((index + 1).to_string(), theme::ACCENT_TEXT)];
            paint_line(ui, rect.left(), rect.center().y, 22.0, &number);
            let room = rect.width() - 22.0 - ICON_WIDTH * 2.0;
            paint_line(ui, rect.left() + 22.0, rect.center().y, room, &[plain(&self.name(*id))]);
            change = move_or_remove(ui, rect, index, "раньше").or(change);
        }
        if let Some(change) = change {
            change.apply(&mut self.settings.ban.list_mut(picker.slot).champions);
            picker.focus = true;
        }
    }

    /// Поиск и чемпионы, которых можно добавить.
    fn show_found(&mut self, ui: &mut Ui, picker: &mut Picker) {
        let id = egui::Id::unique("ban_search");
        // Enter добавляет первого найденного. Забираем его себе, иначе поле потеряет курсор.
        let enter = ui.memory(|m| m.has_focus(id)) && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter));
        let field = egui::TextEdit::singleline(&mut picker.query)
            .id(id)
            .font(theme::mono(FONT))
            .text_color(theme::TEXT)
            .hint_text(RichText::new("добавить: дрейвен или draven").color(theme::TEXT_MUTED))
            .desired_width(f32::INFINITY);
        let field = ui.add(field);
        if std::mem::take(&mut picker.focus) {
            field.request_focus();
        }
        ui.add_space(8.0);

        let mut added = None;
        let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), FOUND_HEIGHT), Sense::hover());
        let mut inside = ui.new_child(UiBuilder::new().max_rect(area).layout(Layout::top_down(Align::Min)));
        match &self.champions {
            Champions::Ready(list) => {
                let found = find(list, &picker.query, &self.settings.ban.list(picker.slot).champions);
                // Из одних пробелов искать нечего: первым был бы просто первый по алфавиту.
                if enter && !search_key(&picker.query).is_empty() {
                    added = found.first().map(|champion| champion.id);
                }
                if found.is_empty() {
                    paint_line(ui, area.left() + INSET, area.top() + FOUND_ROW / 2.0, area.width(), &muted("такого чемпиона нет"));
                }
                let mut scroll = egui::ScrollArea::vertical().id_salt("ban_champions").auto_shrink([false, false]);
                if field.changed() {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                inside.spacing_mut().item_spacing.y = 0.0;
                scroll.show_rows(&mut inside, FOUND_ROW, found.len(), |ui, rows| {
                    for champion in &found[rows] {
                        if champion_row(ui, champion).clicked() {
                            added = Some(champion.id);
                        }
                    }
                });
            }
            Champions::Failed(error) => {
                let text = RichText::new(format!("Список чемпионов не загрузился. {error}")).font(theme::mono(12.0));
                inside.add(Label::new(text.color(theme::AMBER_TEXT)).wrap());
                if inside.add(Button::outline("повторить").small()).clicked() {
                    self.load_champions();
                }
            }
            Champions::NotAsked | Champions::Loading => {
                inside.horizontal(|ui| {
                    spinner(ui, 14.0);
                    ui.label(RichText::new("загружаю список чемпионов…").font(theme::mono(FONT)).color(theme::TEXT_MUTED));
                });
            }
        }
        if let Some(id) = added {
            self.settings.ban.list_mut(picker.slot).add(id);
            picker.query.clear();
            picker.focus = true;
        }
    }
}

const QUEUE_OFF: &str = "в этих играх автобан выключен";
const NO_BANS: &str = "в этом режиме автобана нет";
const BY_HAND: &str = "без автобана";

/// «любая», «топ», «лес»…
fn slot_name(slot: BanSlot) -> String {
    match slot {
        BanSlot::Any => "любая".into(),
        BanSlot::Role(role) => lane_name(role),
    }
}

fn moment_note(moment: BanMoment) -> &'static str {
    match moment {
        BanMoment::AtOnce => "Бан уйдёт в ту же секунду, как начнутся баны: передумать не успеете.",
        BanMoment::AfterPause => {
            "Чемпион сразу появится в клиенте на месте бана, через 5 секунд приложение его подтвердит. Выберете за это \
             время другого — оно не вмешается."
        }
        BanMoment::AtEnd => {
            "Чемпион сразу появится в клиенте на месте бана, а подтвердит его приложение за 5 секунд до конца. Успеете \
             увидеть, кого хотят взять союзники, и передумать."
        }
    }
}

// ----- Поиск чемпиона ---------------------------------------------------------------------

/// Кого можно добавить: по-русски или по-английски, даже если забыли переключить раскладку.
/// Сначала те, чьё имя с этого начинается; уже выбранных не показываем.
fn find<'a>(champions: &'a [Champion], query: &str, chosen: &[i32]) -> Vec<&'a Champion> {
    let search = |query: &str| {
        let mut found: Vec<(bool, &Champion)> = Vec::new();
        for champion in champions.iter().filter(|c| !chosen.contains(&c.id)) {
            let names = [search_key(&champion.name), search_key(&champion.english)];
            if names.iter().any(|name| name.contains(query)) {
                found.push((!names.iter().any(|name| name.starts_with(query)), champion));
            }
        }
        // Сортировка не меняет порядок равных: внутри групп остаётся алфавит.
        found.sort_by_key(|(inside, _)| *inside);
        found.into_iter().map(|(_, champion)| champion).collect::<Vec<_>>()
    };
    let found = search(&search_key(query));
    let swapped = search_key(&swap_layout(&query.to_lowercase()));
    // «ъ» в другой раскладке — скобка: искать уже нечего.
    if found.is_empty() && !swapped.is_empty() { search(&swapped) } else { found }
}

/// Строчными, «ё» как «е», без пробелов и знаков: «К'Санте» → «ксанте».
fn search_key(text: &str) -> String {
    text.to_lowercase().replace('ё', "е").chars().filter(|c| c.is_alphanumeric()).collect()
}

// ----- Кусочки окна -----------------------------------------------------------------------

/// «Поднять» или «убрать» строку списка.
#[derive(Clone, Copy)]
enum Change {
    Up(usize),
    Remove(usize),
}

impl Change {
    fn apply<T>(self, list: &mut Vec<T>) {
        match self {
            Self::Up(index) => list.swap(index - 1, index),
            Self::Remove(index) => {
                list.remove(index);
            }
        }
    }
}

/// Значки в конце строки: ↑ (у первой его нет) и ×.
fn move_or_remove(ui: &mut Ui, row: Rect, index: usize, up: &str) -> Option<Change> {
    let mut button = |icon, from_right: f32, hint: &str| {
        let corner = pos2(row.right() - ICON_WIDTH * from_right, row.top());
        let spot = Rect::from_min_size(corner, vec2(ICON_WIDTH, row.height()));
        place(ui, spot, |ui| ui.add(IconButton::new(icon).size(24.0)).on_hover_text(hint).clicked())
    };
    let raised = index > 0 && button(Icon::Up, 2.0, up);
    let removed = button(Icon::Close, 1.0, "убрать");
    if removed {
        Some(Change::Remove(index))
    } else {
        raised.then_some(Change::Up(index))
    }
}

fn plain(text: &str) -> Part {
    (text.to_string(), theme::TEXT)
}

fn muted(text: impl Into<String>) -> Vec<Part> {
    vec![(text.into(), theme::TEXT_MUTED)]
}

fn amber(text: String) -> Part {
    (text, theme::AMBER_TEXT)
}

fn gap() -> Part {
    (GAP.to_string(), theme::TEXT)
}

fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::CARD)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .inner_margin(Margin::symmetric(14, 9))
}

/// Колонка заданной ширины; промежутки внутри расставляем сами.
fn column(ui: &mut Ui, width: f32, contents: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(vec2(width, 0.0), Layout::top_down(Align::Min), |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing = vec2(8.0, 0.0);
        contents(ui);
    });
}

/// Рисует виджеты в заданном месте строки, по середине её высоты.
fn place<R>(ui: &mut Ui, spot: Rect, contents: impl FnOnce(&mut Ui) -> R) -> R {
    contents(&mut ui.new_child(UiBuilder::new().max_rect(spot).layout(Layout::left_to_right(Align::Center))))
}

/// Одна строка текста: не помещается — кончается многоточием. Возвращает, поместилась ли.
fn paint_line(ui: &Ui, left: f32, middle: f32, width: f32, parts: &[Part]) -> bool {
    let mut line = colored(parts);
    line.wrap = TextWrapping::truncate_at_width(width.max(0.0));
    let line = ui.painter().layout_job(line);
    let fits = !line.elided;
    ui.painter().galley(pos2(left, middle - line.size().y / 2.0), line, theme::TEXT);
    fits
}

fn checkbox(ui: &mut Ui, on: &mut bool, text: &str) -> Response {
    ui.checkbox(on, RichText::new(text).font(theme::mono(FONT)).color(theme::TEXT))
}

/// Подписи колонок (отступ слева и текст) и черта под ними.
fn table_head(ui: &mut Ui, titles: &[(f32, &str)]) {
    let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
    let painter = ui.painter();
    for (left, title) in titles {
        let at = pos2(head.left() + left, head.center().y);
        painter.text(at, Align2::LEFT_CENTER, title, theme::mono(FONT), theme::TEXT_MUTED);
    }
    painter.hline(head.x_range(), head.bottom() - 0.5, Stroke::new(1.0, theme::BORDER));
    ui.add_space(4.0);
}

/// «когда   [сразу | через 5 с | под конец]».
fn option(ui: &mut Ui, label: &str, contents: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(INSET + OPTION_WIDTH, 28.0), Sense::hover());
        paint_line(ui, rect.left() + INSET, rect.center().y, OPTION_WIDTH, &muted(label));
        contents(ui);
    });
}

/// Содержимое с отступом слева, как у текста в строках.
fn indented(ui: &mut Ui, contents: impl FnOnce(&mut Ui)) {
    egui::Frame::new().inner_margin(Margin { left: INSET as i8, ..Margin::ZERO }).show(ui, contents);
}

/// Пояснение под настройкой.
fn note(ui: &mut Ui, text: &str) {
    indented(ui, |ui| {
        ui.add(Label::new(RichText::new(text).font(theme::mono(12.0)).color(theme::TEXT_MUTED)).wrap());
    });
}

/// «дрейвен                draven» — щелчок добавляет в список.
fn champion_row(ui: &mut Ui, champion: &Champion) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), FOUND_ROW), Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    let painter = ui.painter();
    if response.hovered() {
        painter.rect_filled(rect, 0, white(13));
    }
    let right = pos2(rect.right() - INSET, rect.center().y);
    painter.text(right, Align2::RIGHT_CENTER, &champion.english, theme::mono(11.5), theme::TEXT_MUTED);
    paint_line(ui, rect.left() + INSET, rect.center().y, rect.width() - INSET * 2.0, &[plain(&champion.name)]);
    response
}

/// Строка над командой. Возвращает нажатую кнопку.
fn strip_line(ui: &mut Ui, line: &StripLine) -> Option<Click> {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), STRIP_ROW), Sense::hover());
    let mut right = rect.right();
    let mut clicked = None;
    if let Some((text, click)) = line.button {
        let mut side = ui.new_child(UiBuilder::new().max_rect(rect).layout(Layout::right_to_left(Align::Center)));
        let button = side.add(Button::outline(text).small());
        right = button.rect.left() - BLOCK_GAP;
        clicked = button.clicked().then_some(click);
    }
    paint_line(ui, rect.left(), rect.center().y, LABEL_WIDTH, &muted(line.label));
    let left = rect.left() + LABEL_WIDTH;
    if !paint_line(ui, left, rect.center().y, right - left, &line.text) {
        // Списки длинные, а окно узкое: целиком — в подсказке.
        response.on_hover_text(colored(&line.text));
    }
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lobby::Position;
    use eframe::egui::{Event, PointerButton, Pos2, RawInput};

    const DRAVEN: i32 = 119;
    const SAMIRA: i32 = 360;
    const YUUMI: i32 = 350;
    const NUNU: i32 = 20;
    /// Ширина вкладки в самом узком окне.
    const NARROW: f32 = 908.0;

    fn champions() -> Vec<Champion> {
        let list = [
            (103, "ари", "ahri"),
            (131, "диана", "diana"),
            (DRAVEN, "дрейвен", "draven"),
            (777, "ёнэ", "yone"),
            (897, "к'санте", "k'sante"),
            (NUNU, "нуну и виллумп", "nunu & willump"),
            (SAMIRA, "самира", "samira"),
            (YUUMI, "юми", "yuumi"),
        ];
        list.map(|(id, name, english)| Champion { id, name: name.into(), english: english.into() }).into()
    }

    /// Бот банит Дрейвена или Самиру, остальные — Юми; сейчас выбор чемпионов.
    fn panel() -> DraftPanel {
        let mut panel = DraftPanel { phase: LobbyPhase::ChampSelect, ..DraftPanel::default() };
        panel.set_champions(Ok(champions()));
        panel.settings.ban.enabled = true;
        panel.settings.ban.bottom.champions = vec![DRAVEN, SAMIRA];
        panel.settings.ban.any.champions = vec![YUUMI];
        panel.settings.spells.enabled = true;
        panel
    }

    fn text(parts: &[Part]) -> String {
        parts.iter().map(|(text, _)| text.as_str()).collect()
    }

    /// Обе строки над командой: текст и кнопка в скобках.
    fn strip(panel: &DraftPanel, queue_id: i32, now: Instant) -> [String; 2] {
        panel.strip(queue_id, now).map(|line| match line.button {
            Some((button, _)) => format!("{} [{button}]", text(&line.text)),
            None => text(&line.text),
        })
    }

    #[test]
    fn strip_tells_what_the_ban_is_doing() {
        let now = Instant::now();
        let at = |secs| now + Duration::from_secs(secs);
        let ally = Some((DRAVEN, Taken::Ally));
        let bar = |on, off| "█".repeat(on) + &"░".repeat(off);
        let cases = [
            (BanStatus::Ahead { champion: DRAVEN, instead_of: None }, "дрейвен  баны ещё не начались [без автобана]".into()),
            (BanStatus::Ahead { champion: SAMIRA, instead_of: ally }, "самира  дрейвен уже у союзника [без автобана]".into()),
            (
                BanStatus::Waiting { champion: DRAVEN, instead_of: None, from: now, until: at(5) },
                format!("дрейвен  {} через 5 с  в клиенте уже стоит [отменить]", bar(0, 20)),
            ),
            (
                BanStatus::Waiting { champion: SAMIRA, instead_of: ally, from: now - Duration::from_secs(3), until: at(1) },
                format!("самира  {} через 1 с  дрейвен уже у союзника [отменить]", bar(15, 5)),
            ),
            (
                BanStatus::Waiting { champion: DRAVEN, instead_of: None, from: now, until: now },
                format!("дрейвен  {} подтверждаю…  в клиенте уже стоит [отменить]", bar(20, 0)),
            ),
            (BanStatus::Done { champion: Some(DRAVEN), instead_of: None }, "✓ дрейвен  бан сделан [изменить]".into()),
            (
                BanStatus::Done { champion: Some(SAMIRA), instead_of: Some((DRAVEN, Taken::Banned)) },
                "✓ самира  бан сделан · дрейвен уже в банах [изменить]".into(),
            ),
            (BanStatus::Done { champion: None, instead_of: None }, "бан пропущен [изменить]".into()),
            (BanStatus::Yours(Some(YUUMI)), "юми  выбрали вы — подтвердите сами [изменить]".into()),
            (BanStatus::Yours(None), "никого  выбрали вы — подтвердите сами [изменить]".into()),
            (BanStatus::AllTaken, "! все из списка заняты — выберите бан в клиенте сами [изменить]".into()),
            (BanStatus::Refused, "! клиент не принял бан — забаньте сами [изменить]".into()),
            (
                BanStatus::NoList(Some(Position::Jungle)),
                "для роли «лес» никто не выбран — баните сами [изменить]".into(),
            ),
            (BanStatus::NoList(None), "никто не выбран — баните сами [изменить]".into()),
            (BanStatus::RoleOff(Position::Bottom), "на роли «бот» без автобана [изменить]".into()),
            (BanStatus::Skipped, "в этой игре без автобана [вернуть]".into()),
            (BanStatus::QueueOff, "в этих играх автобан выключен [изменить]".into()),
            (BanStatus::NoBans, "в этом режиме автобана нет [изменить]".into()),
        ];
        let mut panel = panel();
        for (status, expected) in cases {
            panel.state.ban = Some(status);
            let [ban, spells] = strip(&panel, 420, now);
            assert_eq!(ban, expected);
            // «Изменить» всегда под рукой, и всегда одна.
            assert_eq!(ban.contains("[изменить]"), !spells.contains("[изменить]"), "{ban} / {spells}");
        }
    }

    #[test]
    fn strip_before_the_game() {
        let now = Instant::now();
        let mut panel = panel();
        panel.phase = LobbyPhase::Queue;
        // Осталось от прошлой игры: до выбора чемпионов не показываем.
        panel.state.ban = Some(BanStatus::Skipped);
        panel.state.spells = Some(SpellStatus { d: 4, f: 7, note: SpellNote::InPlace });
        assert_eq!(strip(&panel, 440, now), ["бот дрейвен › самира · остальные юми [изменить]", "скачок на D · кара на F"]);
        panel.open = true;
        assert_eq!(strip(&panel, 440, now)[0], "бот дрейвен › самира · остальные юми [свернуть]");
        assert_eq!(strip(&panel, 700, now)[0], "в этих играх автобан выключен [свернуть]");
        assert_eq!(strip(&panel, 450, now)[0], "в этом режиме автобана нет [свернуть]");
        assert!(strip(&panel, 0, now)[0].starts_with("бот"), "очередь ещё неизвестна");

        // Выключено: свернуть настройку всё равно есть чем.
        panel.settings.ban.enabled = false;
        panel.settings.spells.enabled = false;
        assert_eq!(strip(&panel, 440, now), ["выключен [включить]", "выключены [свернуть]"]);
        panel.open = false;
        assert_eq!(strip(&panel, 440, now), ["выключен [включить]", "выключены [включить]"]);
        panel.settings.spells = crate::draft::SpellKeys { enabled: true, rules: Vec::new() };
        assert_eq!(strip(&panel, 440, now)[1], "ни одного не выбрано [изменить]");
    }

    #[test]
    fn strip_tells_where_the_spells_are() {
        let mut panel = panel();
        for (note, expected) in [
            (SpellNote::Reversed, "D скачок   F исцеление  стоят наоборот"),
            (SpellNote::Swapped, "D скачок   F исцеление  ✓ поменял местами"),
            (SpellNote::InPlace, "D скачок   F исцеление  ✓ уже на своих местах"),
            (SpellNote::NoRule, "D скачок   F исцеление  правил для них нет, не трогаю"),
            (SpellNote::Refused, "D скачок   F исцеление  стоят наоборот, клиент не даёт поменять"),
        ] {
            panel.state.spells = Some(SpellStatus { d: 4, f: 7, note });
            assert_eq!(strip(&panel, 420, Instant::now())[1], expected);
        }
    }

    #[test]
    fn summary_and_role_lists() {
        let mut panel = panel();
        let slot = |role| BanSlot::Role(role);
        assert_eq!(text(&panel.role_list(BanSlot::Any)), "юми");
        assert_eq!(text(&panel.role_list(slot(Position::Bottom))), "дрейвен › самира");
        assert_eq!(text(&panel.role_list(slot(Position::Top))), "как на любой: юми");
        panel.settings.ban.top.by_hand = true;
        assert_eq!(text(&panel.role_list(slot(Position::Top))), "без автобана");
        assert_eq!(text(&panel.ban_summary()), "топ без автобана · бот дрейвен › самира · остальные юми");
        for role in [Position::Jungle, Position::Middle, Position::Utility] {
            panel.settings.ban.list_mut(slot(role)).by_hand = true;
        }
        assert!(text(&panel.ban_summary()).ends_with("поддержка без автобана · в запасе юми"));
        panel.settings.ban.any.champions.clear();
        assert!(text(&panel.ban_summary()).ends_with("поддержка без автобана"));

        panel.settings.ban = crate::draft::AutoBan::default();
        assert_eq!(text(&panel.ban_summary()), "на любой роли никого");
        assert_eq!(text(&panel.role_list(slot(Position::Top))), "никого");
        // Список чемпионов ещё не пришёл.
        panel.champions = Champions::Loading;
        assert_eq!(panel.name(DRAVEN), "№119");
    }

    #[test]
    fn search_understands_both_languages_and_layouts() {
        let list = champions();
        let names = |query: &str, chosen: &[i32]| -> Vec<String> {
            find(&list, query, chosen).into_iter().map(|c| c.name.clone()).collect()
        };
        assert_eq!(names("", &[]).len(), list.len());
        assert_eq!(names("дрей", &[]), ["дрейвен"]);
        assert_eq!(names("Draven", &[]), ["дрейвен"]);
        assert_eq!(names("lhtqd", &[]), ["дрейвен"], "русское имя в английской раскладке");
        assert_eq!(names("вкфмут", &[]), ["дрейвен"], "и наоборот");
        assert_eq!(names("енэ", &[]), ["ёнэ"]);
        assert_eq!(names("ксанте", &[]), ["к'санте"]);
        assert_eq!(names("нуну и", &[]), ["нуну и виллумп"]);
        // Сначала те, чьё имя начинается с запроса: «диана» и «дрейвен», а «ari» нет ни у кого.
        assert_eq!(names("d", &[]), ["диана", "дрейвен"]);
        assert_eq!(names("ра", &[]), ["самира"]);
        assert_eq!(names("дрей", &[DRAVEN]), Vec::<String>::new(), "уже выбран");
        assert_eq!(names("ъъъ", &[]), Vec::<String>::new());
    }

    #[test]
    fn buttons_send_commands() {
        let mut panel = DraftPanel::default();
        panel.click(Click::EnableBan);
        assert!(panel.settings.ban.enabled && panel.open, "банить некого — показываем, где это выбрать");
        assert!(matches!(&panel.take_commands()[..], [Command::SetDraft(settings)] if settings.ban.enabled));
        panel.click(Click::Edit);
        assert!(!panel.open && panel.take_commands().is_empty());
        panel.click(Click::EnableSpells);
        assert!(panel.settings.spells.enabled && !panel.open, "скачок и кара уже в списке");
        panel.click(Click::Skip(true));
        panel.click(Click::Skip(false));
        let commands = panel.take_commands();
        assert!(matches!(commands[..], [Command::SetDraft(_), Command::SkipBan(true), Command::SkipBan(false)]));
    }

    #[test]
    fn setup_folds_when_the_game_is_found() {
        let mut panel = DraftPanel::default();
        panel.enter(LobbyPhase::Idle);
        assert!(matches!(panel.take_commands()[..], [Command::LoadChampions]));
        let open = |panel: &mut DraftPanel| {
            panel.open = true;
            panel.picker = Some(Picker { slot: BanSlot::Any, query: String::new(), focus: false });
        };
        for (from, to, folds) in [
            (LobbyPhase::NoClient, LobbyPhase::Idle, false),
            (LobbyPhase::Idle, LobbyPhase::Party, true),
            (LobbyPhase::Party, LobbyPhase::Queue, false),
            (LobbyPhase::Queue, LobbyPhase::ChampSelect, true),
            (LobbyPhase::ChampSelect, LobbyPhase::ChampSelect, false),
            (LobbyPhase::ChampSelect, LobbyPhase::Queue, false),
            (LobbyPhase::ChampSelect, LobbyPhase::InGame, true),
        ] {
            panel.enter(from);
            open(&mut panel);
            panel.enter(to);
            assert_eq!(!panel.open && !panel.is_picking(), folds, "{from:?} → {to:?}");
        }
        assert!(panel.take_commands().is_empty(), "список чемпионов просим один раз");
    }

    // ----- Вкладка целиком ------------------------------------------------------------

    fn draw(ctx: &egui::Context, width: f32, events: Vec<Event>, contents: impl FnMut(&mut Ui)) {
        let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 900.0)));
        ctx.run_ui(RawInput { screen_rect, events, ..RawInput::default() }, contents).drop_without_applying_deltas();
    }

    /// Рисуется без паники при любой ширине, на каждом этапе и с любым открытым списком.
    #[test]
    fn draws_everywhere() {
        let ctx = egui::Context::default();
        let now = Instant::now();
        for width in [200.0, NARROW, 1068.0, 1888.0] {
            for phase in [LobbyPhase::Idle, LobbyPhase::Party, LobbyPhase::ChampSelect, LobbyPhase::InGame] {
                let mut panel = panel();
                panel.phase = phase;
                panel.state.ban = Some(BanStatus::Waiting { champion: DRAVEN, instead_of: None, from: now, until: now });
                panel.state.spells = Some(SpellStatus { d: 7, f: 4, note: SpellNote::Reversed });
                let show = |panel: &mut DraftPanel| {
                    draw(&ctx, width, Vec::new(), |ui| {
                        panel.show_strip(ui, phase, 420);
                        panel.show_idle(ui, phase);
                    });
                };
                panel.open = true;
                panel.adding_spell = true;
                show(&mut panel);
                for slot in BanSlot::ALL {
                    panel.picker = Some(Picker { slot, query: String::new(), focus: true });
                    show(&mut panel);
                }
                panel.settings.ban.any.champions = vec![1, 2, 3, 4, 5];
                panel.picker = Some(Picker { slot: BanSlot::Any, query: String::new(), focus: true });
                show(&mut panel);
                for champions in [Champions::Loading, Champions::Failed("Нет сети".into())] {
                    panel.champions = champions;
                    panel.picker = Some(Picker { slot: BanSlot::Role(Position::Top), query: "а".into(), focus: false });
                    show(&mut panel);
                }
            }
        }
    }

    /// Самые длинные строки помещаются в самом узком окне: текст не обрезан и не заходит на кнопку.
    #[test]
    fn longest_lines_fit_the_narrow_window() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let now = Instant::now();
        let other = Some((NUNU, Taken::Enemy));
        let mut panel = panel();
        draw(&ctx, NARROW, Vec::new(), |_| {}); // шрифты подключаются со следующего кадра
        for status in [
            BanStatus::Ahead { champion: NUNU, instead_of: other },
            BanStatus::Waiting { champion: NUNU, instead_of: other, from: now, until: now + Duration::from_secs(25) },
            BanStatus::Done { champion: Some(NUNU), instead_of: other },
            BanStatus::Yours(Some(NUNU)),
            BanStatus::AllTaken,
            BanStatus::NoList(Some(Position::Utility)),
        ] {
            panel.state.ban = Some(status);
            panel.state.spells = Some(SpellStatus { d: 14, f: 14, note: SpellNote::Refused });
            draw(&ctx, NARROW, Vec::new(), |ui| {
                for line in panel.strip(420, now) {
                    // Поля карточки 14 px с каждой стороны, кнопка «без автобана» — самая широкая.
                    let button = 100.0 + BLOCK_GAP;
                    let room = NARROW - 28.0 - LABEL_WIDTH - button;
                    let width = ui.painter().layout_job(colored(&line.text)).size().x;
                    assert!(width <= room, "{}: {width} > {room}", text(&line.text));
                }
            });
        }
        // Настройка: пять чемпионов с самым длинным именем в строку не влезут, а два — обязаны.
        draw(&ctx, NARROW, Vec::new(), |ui| {
            let room = NARROW - COLUMN_GAP - SIDE_WIDTH - INSET * 2.0 - ROLE_WIDTH - 70.0;
            let two = ui.painter().layout_job(colored(&panel.names(&[NUNU, NUNU]))).size().x;
            assert!(two <= room, "{two} > {room}");
        });
    }

    /// Щелчок мышью: навели, нажали, отпустили.
    fn click_at(ctx: &egui::Context, panel: &mut DraftPanel, pos: Pos2) {
        let button = |pressed| Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
        for events in [vec![Event::PointerMoved(pos)], vec![button(true)], vec![button(false)]] {
            draw(ctx, 1068.0, events, |ui| panel.show_idle(ui, LobbyPhase::Idle));
        }
    }

    fn press(ctx: &egui::Context, panel: &mut DraftPanel, key: Key) {
        let event = Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
        draw(ctx, 1068.0, vec![event], |ui| panel.show_idle(ui, LobbyPhase::Idle));
    }

    fn type_text(ctx: &egui::Context, panel: &mut DraftPanel, text: &str) {
        draw(ctx, 1068.0, vec![Event::Text(text.into())], |ui| panel.show_idle(ui, LobbyPhase::Idle));
    }

    /// Всё с начала до конца, как это сделает человек: щёлкнул по роли, набрал имя, Enter.
    #[test]
    fn a_champion_is_added_from_the_keyboard() {
        let ctx = egui::Context::default();
        let mut panel = DraftPanel::default();
        panel.set_champions(Ok(champions()));
        let bottom = BanSlot::Role(Position::Bottom);
        let row = (0..60).map(|step| pos2(200.0, 10.0 + step as f32 * 5.0)).find(|pos| {
            panel.picker = None;
            click_at(&ctx, &mut panel, *pos);
            panel.picker.as_ref().is_some_and(|picker| picker.slot == bottom)
        });
        let row = row.expect("по строке «бот» можно щёлкнуть");
        panel.settings = DraftSettings::default(); // пока искали строку, задели галочку
        panel.take_commands();

        type_text(&ctx, &mut panel, "lhtq"); // «дрей» в английской раскладке
        press(&ctx, &mut panel, Key::Enter);
        assert_eq!(panel.settings.ban.bottom.champions, [DRAVEN]);
        assert!(matches!(&panel.take_commands()[..], [Command::SetDraft(new)] if new.ban.bottom.champions == [DRAVEN]));
        // Поле очистилось, и курсор в нём остался: можно сразу набирать следующего.
        type_text(&ctx, &mut panel, "sam");
        press(&ctx, &mut panel, Key::Enter);
        assert_eq!(panel.settings.ban.bottom.champions, [DRAVEN, SAMIRA]);

        press(&ctx, &mut panel, Key::Escape);
        assert!(!panel.is_picking(), "Esc закрывает список");
        click_at(&ctx, &mut panel, row);
        assert!(panel.is_picking());
        click_at(&ctx, &mut panel, pos2(200.0, 850.0));
        assert!(!panel.is_picking(), "щелчок мимо — тоже");
        assert_eq!(panel.take_commands().len(), 1, "настройки сохранены один раз — после второго чемпиона");
    }

    /// «+ ещё заклинание» закрывают Esc и любой щелчок; щелчок по заклинанию ещё и добавляет его.
    #[test]
    fn a_spell_is_added_or_not() {
        let ctx = egui::Context::default();
        let mut panel = DraftPanel::default();
        panel.set_champions(Ok(champions()));
        let column = |step: usize| pos2(1068.0 - SIDE_WIDTH + 40.0, 10.0 + step as f32 * 5.0);
        let more = (0..60).map(column).find(|pos| {
            click_at(&ctx, &mut panel, *pos);
            panel.adding_spell
        });
        let more = more.expect("по строке «+ ещё заклинание» можно щёлкнуть");
        panel.settings = DraftSettings::default(); // пока искали строку, задели галочку
        assert!(panel.is_picking());
        press(&ctx, &mut panel, Key::Escape);
        assert!(!panel.is_picking(), "Esc закрывает выбор");

        click_at(&ctx, &mut panel, more);
        assert!(panel.is_picking());
        click_at(&ctx, &mut panel, pos2(200.0, 850.0));
        assert!(!panel.is_picking(), "щелчок мимо — тоже");
        assert_eq!(panel.settings, DraftSettings::default(), "ничего не добавилось");

        click_at(&ctx, &mut panel, more);
        click_at(&ctx, &mut panel, more + vec2(0.0, 12.0));
        assert!(!panel.is_picking());
        let spells: Vec<u64> = panel.settings.spells.rules.iter().map(|rule| rule.spell).collect();
        assert_eq!(spells, [4, 11, 12], "первым в списке предлагают телепорт");
    }
}
