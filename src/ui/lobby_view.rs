//! Вкладка «Лобби» в стиле терминала: ваша группа, команда в выборе чемпионов, а в игре —
//! обе команды. Щелчок по строке — профиль игрока на op.gg; клавиши `c` — скопировать
//! ники, `o` — мультипоиск op.gg (они же — подсказки в нижней строке окна).
//!
//! Таблица у обеих команд одна и та же: ранг очереди, в которую играют, игры на выбранном
//! чемпионе, последние 20 игр и где игрок обычно играет. Второй ранг, уровень и пояснения —
//! в подсказке при наведении на строку.
//!
//! Пометки после ника: кнопка «↺ 3» — вы уже играли с ним (или против него) 3 раза, по архиву
//! игр всех ваших аккаунтов, щелчок по ней — последние общие игры; «смурф?» — низкий уровень и много побед в solo/duo. Игроки одной
//! команды, которые, похоже, пришли вместе (общие игры в истории), подкрашены цветом своей
//! пати; порядок строк — по линиям. Пока лобби нет — расписание турниров Clash и настройка
//! автобана и заклинаний; в лобби от неё остаются две строки над командой (см. draft_view.rs).

use std::sync::Arc;

use eframe::egui::text::TextWrapping;
use eframe::egui::{self, Align, Color32, CursorIcon, Galley, Layout, Rect, RichText, Sense, Stroke, StrokeKind, pos2, vec2};

use crate::clash::ClashDay;
use crate::history::{self, Queue};
use crate::lobby::{
    self, Encounters, Habits, Loaded, LobbyPhase, LobbyPlayer, LobbyState, MetGame, PlayHistory, Position, RecentForm,
    TeamSummary,
};
use crate::riot::{RankedStats, Region, RiotId};
use crate::storage::unix_now;
use crate::ui::draft_view::DraftPanel;
use crate::ui::format;
use crate::ui::terminal::{self, FONT, ROW_HEIGHT, job};
use crate::ui::theme::{self, white};

/// Ширины колонок в просторном и в узком окне: позиция, игрок, чемпион, ранг, «на
/// чемпионе», «последние игры». Остаток — «обычно играет» (см. [`columns`]).
const ROOMY: [f32; 6] = [84.0, 262.0, 114.0, 246.0, 112.0, 206.0];
const TIGHT: [f32; 6] = [80.0, 190.0, 104.0, 226.0, 104.0, 190.0];
/// Меньше этого для «обычно играет» не хватит: колонка уходит в подсказку.
const USUAL_WIDTH: f32 = 300.0;
/// Отступ строк слева: под ним полоска пати или «это вы».
const INSET: f32 = 10.0;
/// Промежуток между колонками.
const CELL_GAP: f32 = 8.0;
/// Номер колонки с ником: она рисуется особо (см. [`name_cell`]).
const NAME_COLUMN: usize = 1;

/// Кусочек строки: текст и его цвет.
pub(super) type Part = (String, Color32);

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

/// Что одинаково для всех строк таблицы.
#[derive(Clone, Copy)]
struct View {
    /// Чей ранг в колонке: очереди, в которую играют.
    queue: Queue,
    /// Идёт выбор чемпионов: пустой чемпион — «не выбран».
    picking: bool,
    /// Сервер клиента League — для ссылок на op.gg.
    region: Option<Region>,
    /// Открыто меню (общие игры): щелчок по строке его закрывает, а не открывает op.gg.
    menu_open: bool,
}

/// Рисует вкладку. `region` — сервер клиента League (для ссылок на op.gg), `schedule` —
/// ближайшие дни Clash (показываются, пока лобби нет), `auto_accept` — галочка
/// «автопринятие» в шапке (окно само сохраняет её, если она изменилась), `draft` — автобан и
/// клавиши заклинаний. Возвращает, что сделали щелчком по игроку.
pub fn show(
    ui: &mut egui::Ui,
    state: &LobbyState,
    region: Option<Region>,
    schedule: &[ClashDay],
    auto_accept: &mut bool,
    draft: &mut DraftPanel,
) -> LobbyAction {
    let found = state.players.iter().filter(|p| p.riot_id.is_some()).count();
    header(ui, state, found, auto_accept);
    if let Some(problem) = &state.problem {
        ui.label(RichText::new(format!("! {problem}")).font(theme::mono(12.0)).color(theme::AMBER_TEXT));
    }
    ui.add_space(10.0);

    let view = View {
        queue: state.rank_queue(),
        picking: state.phase == LobbyPhase::ChampSelect,
        region,
        menu_open: egui::Popup::is_any_open(ui.ctx()),
    };
    let mut action = LobbyAction::None;
    egui::ScrollArea::vertical()
        .id_salt("lobby_page")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            draft.show_strip(ui, state.phase, state.queue_id);
            if state.players.is_empty() && state.enemies.is_empty() {
                empty_state(ui, state.phase);
                if !schedule.is_empty() {
                    ui.add_space(14.0);
                    clash_schedule(ui, schedule);
                }
                draft.show_idle(ui, state.phase);
            }
            if !state.enemies.is_empty() {
                team_table(ui, "противники", theme::RED_TEXT, &state.enemies, view, &mut action);
                ui.add_space(14.0);
            }
            if !state.players.is_empty() {
                let title = match state.phase {
                    LobbyPhase::Party | LobbyPhase::Queue => "ваша группа",
                    _ => "ваша команда",
                };
                team_table(ui, title, theme::ACCENT_TEXT, &state.players, view, &mut action);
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

/// Команда: заголовок со средними, шапка таблицы и строки.
fn team_table(
    ui: &mut egui::Ui,
    title: &str,
    color: Color32,
    team: &[LobbyPlayer],
    view: View,
    action: &mut LobbyAction,
) {
    let font = theme::mono(12.5);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        ui.label(RichText::new(title).font(font.clone()).color(color));
        if let Some(text) = summary_text(TeamSummary::of(team, view.queue)) {
            ui.label(RichText::new(text).font(font).color(theme::TEXT_MUTED));
        }
    });
    ui.add_space(4.0);

    let columns = columns(ui.available_width());
    table_head(ui, view.queue, &columns);
    ui.push_id(title, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        for player in team {
            let smurf = (!player.is_self).then(|| lobby::smurf_hint(player.profile.ready())).flatten();
            let tip = Tip {
                facts: facts(player, view.queue),
                notes: notes(player, smurf.as_deref()),
            };
            let (rect, hovered) = link_row(ui, player, &tip, view, action);
            let chip = row(ui, rect, player, smurf.is_some(), hovered, view, &columns);
            if let (Some((place, label)), Some(met)) = (chip, &player.met) {
                met_button(ui, place, label, player, met, view, action);
            }
        }
    });
}

/// «в среднем изумруд IV · 54% побед в последних играх»; `None` — сказать пока нечего.
fn summary_text(summary: TeamSummary) -> Option<String> {
    let rank = summary.rank.map(|value| match history::division_at(value) {
        // Римские цифры — большими буквами, как и в самой таблице.
        (tier, Some(division)) => format!("{} {}", tier.label_ru().to_lowercase(), division.roman()),
        (tier, None) => tier.label_ru().to_lowercase(),
    });
    let winrate = summary.winrate.map(|wr| format!("{wr}% побед в последних играх"));
    let parts: Vec<String> = rank.into_iter().chain(winrate).collect();
    (!parts.is_empty()).then(|| format!("в среднем {}", parts.join(" · ")))
}

/// Ширины колонок таблицы шириной `available`. Их семь, если есть место для «обычно
/// играет», иначе шесть — и остаток достаётся «последним играм».
fn columns(available: f32) -> Vec<f32> {
    let room = available - INSET;
    let (tight, roomy) = (TIGHT.iter().sum::<f32>(), ROOMY.iter().sum::<f32>());
    // 0 — узкое окно, 1 — просторное, между ними — плавно.
    let share = ((room - tight) / (roomy - tight)).clamp(0.0, 1.0);
    let mut widths: Vec<f32> = TIGHT.iter().zip(ROOMY).map(|(narrow, wide)| narrow + (wide - narrow) * share).collect();
    let rest = room - widths.iter().sum::<f32>();
    if rest >= USUAL_WIDTH {
        widths.push(rest);
    } else if let Some(last) = widths.last_mut() {
        *last += rest;
    }
    widths
}

/// Шапка таблицы: названия колонок и черта под ними.
fn table_head(ui: &mut egui::Ui, queue: Queue, columns: &[f32]) {
    let rank = queue.label().to_lowercase();
    let titles = ["поз", "игрок", "чемпион", rank.as_str(), "на чемпионе", "последние игры", "обычно играет"];
    let font = theme::mono(FONT);
    let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
    let painter = ui.painter();
    let mut x = head.left() + INSET;
    for (title, width) in titles.into_iter().zip(columns) {
        painter.text(pos2(x, head.center().y), egui::Align2::LEFT_CENTER, title, font.clone(), theme::TEXT_HINT);
        x += width;
    }
    painter.hline(head.x_range(), head.bottom() - 0.5, Stroke::new(1.0, theme::BORDER));
    ui.add_space(4.0);
}

/// Подсказка строки.
struct Tip {
    /// То, что не поместилось в таблицу: («уровень», «187»).
    facts: Vec<(String, String)>,
    /// Пояснения к пометкам.
    notes: Vec<String>,
}

impl Tip {
    fn is_empty(&self) -> bool {
        self.facts.is_empty() && self.notes.is_empty()
    }

    fn show_facts(&self, ui: &mut egui::Ui) {
        let font = theme::mono(11.5);
        for (name, value) in &self.facts {
            let name = format!("{name}  ");
            ui.label(job(&[(&name, theme::TEXT_MUTED), (value, theme::TEXT)], &font));
        }
    }

    fn show_notes(&self, ui: &mut egui::Ui) {
        for note in &self.notes {
            ui.add_space(6.0);
            ui.label(RichText::new(note).font(theme::mono(11.5)).color(theme::AMBER_TEXT));
        }
    }
}

/// Последняя строка подсказки: что сделает щелчок.
fn click_hint(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(text).font(theme::mono(11.0)).color(theme::TEXT_HINT));
}

/// Строка таблицы: щелчок по любому её месту — профиль игрока на op.gg. Общие игры
/// открывает только кнопка «↺ 3» (см. [`met_button`]). Возвращает (место строки, наведена ли).
fn link_row(
    ui: &mut egui::Ui,
    player: &LobbyPlayer,
    tip: &Tip,
    view: View,
    action: &mut LobbyAction,
) -> (Rect, bool) {
    let link = match (view.region, &player.riot_id) {
        (Some(region), Some(id)) => Some(lobby::opgg_profile_url(region, id)),
        _ => None,
    };
    let sense = if link.is_some() { Sense::click() } else { Sense::hover() };
    let (rect, mut response) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), sense);

    // Под открытым меню общих игр подсказка только мешала бы.
    if !view.menu_open && (link.is_some() || !tip.is_empty()) {
        response = response.on_hover_ui(|ui| {
            ui.set_max_width(ui.spacing().tooltip_width);
            tip.show_facts(ui);
            tip.show_notes(ui);
            if link.is_some() {
                click_hint(ui, "щелчок — профиль на op.gg");
            }
        });
    }
    let Some(url) = link else {
        return (rect, false);
    };
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    // Щелчок мимо открытого меню только закрывает его.
    if response.clicked() && !view.menu_open {
        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
        *action = LobbyAction::OpenedProfile;
    }
    (rect, response.hovered())
}

/// Кнопка «↺ 3» после ника: щелчок — меню последних общих игр, щелчок по игре в нём
/// открывает «Подробности игры».
fn met_button(
    ui: &egui::Ui,
    rect: Rect,
    label: Arc<Galley>,
    player: &LobbyPlayer,
    met: &Encounters,
    view: View,
    action: &mut LobbyAction,
) {
    let mut response = ui
        .interact(rect, ui.scope_id().with(("met", &player.puuid)), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    if !view.menu_open {
        response = response.on_hover_ui(|ui| {
            let text = RichText::new("щелчок — последние игры с этим игроком");
            ui.label(text.font(theme::mono(11.0)).color(theme::TEXT_MUTED));
        });
    }
    let open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&response));
    let (fill, border, text) = if open || response.hovered() {
        (theme::AMBER_TEXT, theme::AMBER_TEXT, theme::ON_ACCENT)
    } else {
        (theme::alpha(theme::AMBER_TEXT, 31), theme::alpha(theme::AMBER_TEXT, 85), theme::AMBER_TEXT)
    };
    let painter = ui.painter();
    painter.rect(rect, 4, fill, Stroke::new(1.0, border), StrokeKind::Inside);
    painter.galley_with_override_text_color(rect.center() - label.size() / 2.0, label, text);

    egui::Popup::menu(&response).show(|ui| {
        ui.set_width(MET_WIDTH);
        if let Some(game) = met_panel(ui, met, unix_now()) {
            *action = LobbyAction::OpenMatch(Box::new(game.clone()));
        }
        click_hint(ui, "щелчок по игре — подробности");
    });
}

/// Ширина таблицы общих игр (меню кнопки «↺ 3»).
const MET_WIDTH: f32 = 770.0;
/// Цветная полоска слева и отступ после неё.
const MET_BAR: f32 = 12.0;
/// Колонки: когда, исход, сторона, он, вы, аккаунт; дальше — режим.
const MET_COLUMNS: [f32; 6] = [94.0, 72.0, 56.0, 112.0, 164.0, 130.0];
/// Просвет между колонками.
const MET_GAP: f32 = 6.0;
const MET_HEADERS: [&str; 7] = ["когда", "исход", "", "он на", "вы на", "ваш аккаунт", "режим"];
const MET_ROW_HEIGHT: f32 = 24.0;

/// Итог «↺3 уже встречались · вместе 2 (побед 1) · против 1 (побед 0)» и таблица общих
/// игр. Возвращает игру, по которой щёлкнули.
fn met_panel<'a>(ui: &mut egui::Ui, met: &'a Encounters, now: i64) -> Option<&'a MetGame> {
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
            let (rect, response) = ui.allocate_exact_size(vec2(MET_WIDTH, MET_ROW_HEIGHT), Sense::click());
            met_row(ui, rect, game, now, response.hovered());
            if response.on_hover_cursor(CursorIcon::PointingHand).clicked() {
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
        vec![(format::days_ago(summary.played_at, now), theme::TEXT_MUTED)],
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
        let clip = Rect::from_x_y_ranges(x..=(x + width - MET_GAP), rect.y_range());
        let parts: Vec<(&str, Color32)> = parts.iter().map(|(t, c)| (t.as_str(), *c)).collect();
        let cell_painter = painter.with_clip_rect(clip);
        let galley = cell_painter.layout_job(job(&parts, &font));
        cell_painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT);
        x += width;
    }
}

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

/// То, чего нет в таблице: ранг второй очереди, уровень, линии и любимые чемпионы.
fn facts(player: &LobbyPlayer, queue: Queue) -> Vec<(String, String)> {
    let mut facts = Vec::new();
    if let Some(profile) = player.profile.ready() {
        let other = queue.other();
        facts.push((other.label().to_lowercase(), rank_cell(Some(other.stats(&profile.ranked))).0));
        facts.push(("уровень".to_string(), profile.summoner_level.to_string()));
    }
    if let Some(PlayHistory { habits, .. }) = player.history.ready() {
        let list = |items: Vec<String>| items.join(" · ");
        if !habits.lanes.is_empty() {
            let lanes = habits.lanes.iter().map(|(lane, games)| format!("{} {games}", lane_name(*lane)));
            facts.push(("линии".to_string(), list(lanes.collect())));
        }
        if !habits.champions.is_empty() {
            let champions = habits.champions.iter().map(|(name, games)| format!("{} {games}", name.to_lowercase()));
            facts.push(("чаще всего".to_string(), list(champions.collect())));
        }
    }
    facts
}

/// Пояснения к пометкам строки.
fn notes(player: &LobbyPlayer, smurf: Option<&str>) -> Vec<String> {
    let mut notes = Vec::new();
    // С общими играми встречи показывает меню кнопки (см. `met_button`), без них — текст.
    if let Some(met) = player.met.as_ref().filter(|m| m.recent.is_empty()) {
        notes.push(met.describe(unix_now()));
    }
    if let Some(smurf) = smurf {
        notes.push(format!("{smurf} Это только догадка по цифрам."));
    }
    notes.extend(player.premade.as_ref().map(premade_note));
    if let Some(PlayHistory { habits, .. }) = player.history.ready()
        && let (Some(usual), Some(now)) = (habits.lane(), player.position)
        && habits.off_lane(Some(now))
    {
        notes.push(format!(
            "Сейчас на линии «{}», хотя обычно играет «{}»: {} из {} последних игр.",
            lane_name(now),
            lane_name(usual),
            habits.games_on(usual),
            habits.lane_games()
        ));
    }
    notes
}

pub(super) fn lane_name(lane: Position) -> String {
    lane.label().to_lowercase()
}

/// Пометки после ника: « (вы)», « смурф?» — и « ↺3», если сами игры показать нельзя
/// (записи в архиве повреждены); обычно вместо неё кнопка (см. [`met_button`]).
fn marks(player: &LobbyPlayer, smurf: bool) -> Vec<Part> {
    let mut marks = Vec::new();
    if player.is_self {
        marks.push((" (вы)".to_string(), theme::ACCENT_TEXT));
    }
    if let Some(met) = player.met.as_ref().filter(|m| m.recent.is_empty()) {
        marks.push((format!(" {}", met.mark()), theme::AMBER_TEXT));
    }
    if smurf {
        marks.push((" смурф?".to_string(), theme::RED_TEXT));
    }
    marks
}

/// Кусочки строки → разметка для рисования.
pub(super) fn colored(parts: &[Part]) -> egui::text::LayoutJob {
    let parts: Vec<(&str, Color32)> = parts.iter().map(|(text, color)| (text.as_str(), *color)).collect();
    job(&parts, &theme::mono(FONT))
}

fn hint(text: &str) -> Vec<Part> {
    vec![(text.to_string(), theme::TEXT_HINT)]
}

/// Кнопка «↺ 3»: отступ от ника, поля вокруг текста и высота.
const CHIP_GAP: f32 = 8.0;
const CHIP_PADDING: f32 = 7.0;
const CHIP_HEIGHT: f32 = 20.0;

/// Ячейка с ником: сам ник, текст кнопки «↺ 3» (если есть общие игры) и пометки.
struct NameCell {
    nick: Arc<Galley>,
    chip: Option<Arc<Galley>>,
    marks: Arc<Galley>,
}

impl NameCell {
    /// Ширина кнопки вместе с отступом от ника; кнопки нет — ноль.
    fn chip_room(chip: Option<&Arc<Galley>>) -> f32 {
        chip.map_or(0.0, |text| CHIP_GAP + 2.0 * CHIP_PADDING + text.size().x)
    }
}

/// Ник, кнопка и пометки. Не помещаются вместе — сокращается ник: остальное важнее.
fn name_cell(painter: &egui::Painter, player: &LobbyPlayer, smurf: bool, width: f32) -> NameCell {
    let nick = match &player.riot_id {
        Some(id) => vec![
            (id.game_name.clone(), theme::TEXT),
            (format!("#{}", id.tag_line), theme::TEXT_MUTED),
        ],
        None if player.puuid.is_empty() => hint("скрытый игрок"),
        None if player.profile.is_waiting() => hint("загружаю…"),
        None => hint("ник неизвестен"),
    };
    let met = player.met.as_ref().filter(|m| !m.recent.is_empty());
    let chip = met.map(|m| painter.layout_job(colored(&[(format!("↺ {}", m.games()), theme::AMBER_TEXT)])));
    let marks = painter.layout_job(colored(&marks(player, smurf)));
    let mut nick = colored(&nick);
    let taken = NameCell::chip_room(chip.as_ref()) + marks.size().x;
    nick.wrap = TextWrapping::truncate_at_width((width - taken).max(CELL_GAP));
    NameCell { nick: painter.layout_job(nick), chip, marks }
}

/// Ранг очереди, в которую играют. Если в ней ранга нет — приглушённо ранг другой:
/// «solo: платина I 40lp».
fn queue_rank(player: &LobbyPlayer, queue: Queue) -> Vec<Part> {
    let profile = match &player.profile {
        _ if player.puuid.is_empty() => return hint("—"),
        Loaded::Waiting => return hint("…"),
        Loaded::Failed => return hint("нет данных"),
        Loaded::Ready(profile) => profile,
    };
    vec![match lobby::shown_rank(&profile.ranked, queue) {
        Some((shown, stats)) if shown != queue => {
            (format!("{}: {}", shown.key(), terminal::rank_text(stats)), theme::TEXT_MUTED)
        }
        found => rank_cell(Some(found.map(|(_, stats)| stats))),
    }]
}

/// Игры на чемпионе, которого он взял: «3 игры · 67%».
fn on_champion(player: &LobbyPlayer) -> Vec<Part> {
    match &player.history {
        _ if player.hidden || player.champion_id <= 0 => hint("—"),
        Loaded::Waiting => hint("…"),
        Loaded::Failed => hint("нет данных"),
        Loaded::Ready(history) => vec![champion_form(&history.form)],
    }
}

/// «3 игры · 67%»; ни одной игры на нём среди последних — «0 из 20» (возможно, первая).
fn champion_form(form: &RecentForm) -> Part {
    if form.games == 0 {
        return ("нет игр".into(), theme::TEXT_HINT);
    }
    let Some(wr) = form.champion_winrate() else {
        return (format!("0 из {}", form.games), theme::AMBER_TEXT);
    };
    let color = if form.champion_games * 4 >= form.games { theme::ACCENT_TEXT } else { theme::TEXT };
    (format!("{} · {wr}%", lobby::games_count(form.champion_games)), color)
}

/// Последние игры: «55% из 20 · kda 3.1 · ▲3».
fn last_games(player: &LobbyPlayer) -> Vec<Part> {
    match &player.history {
        _ if player.hidden || player.puuid.is_empty() => hint("—"),
        Loaded::Waiting => hint("загружаю…"),
        Loaded::Failed => hint("—"),
        Loaded::Ready(history) => recent_form(&history.form),
    }
}

/// «55% из 20 · kda 3.1 · ▲3».
fn recent_form(form: &RecentForm) -> Vec<Part> {
    let Some(wr) = form.winrate() else {
        return hint("—");
    };
    let wr_color = match wr {
        60.. => theme::GREEN_TEXT,
        0..=40 => theme::RED_TEXT,
        _ => theme::TEXT,
    };
    let mut parts = vec![
        (format!("{wr}%"), wr_color),
        (format!(" из {} · kda {:.1}", form.games, form.kda()), theme::TEXT_MUTED),
    ];
    match form.streak {
        3.. => parts.push((format!(" · ▲{}", form.streak), theme::GREEN_TEXT)),
        ..=-3 => parts.push((format!(" · ▼{}", -form.streak), theme::RED_TEXT)),
        _ => {}
    }
    parts
}

/// Где и на ком обычно играет — по последним играм.
fn usual(player: &LobbyPlayer) -> Vec<Part> {
    match &player.history {
        _ if player.hidden || player.puuid.is_empty() => hint("—"),
        Loaded::Waiting => hint("…"),
        Loaded::Ready(history) if history.form.games > 0 => habits_text(&history.habits, player.position),
        Loaded::Ready(_) | Loaded::Failed => hint("—"),
    }
}

/// «топ · гарен 8 · дариус 5 · камилла 3». Линия янтарная, если сейчас игрок не на своей.
fn habits_text(habits: &Habits, now: Option<Position>) -> Vec<Part> {
    let mut parts = Vec::new();
    if let Some(lane) = habits.lane() {
        let color = if habits.off_lane(now) { theme::AMBER_TEXT } else { theme::TEXT_MUTED };
        parts.push((lane_name(lane), color));
    }
    let dot = |parts: &[Part]| if parts.is_empty() { "" } else { " · " };
    for (name, games) in &habits.champions {
        parts.push((format!("{}{} ", dot(&parts), name.to_lowercase()), theme::TEXT_MUTED));
        parts.push((games.to_string(), theme::TEXT_HINT));
    }
    if habits.champions.is_empty() {
        parts.push((format!("{}разные чемпионы", dot(&parts)), theme::TEXT_MUTED));
    }
    parts
}

/// Строка игрока: «бот  ник#тег [↺ 3]  джинкс  алмаз II 64lp · 52% из 230  3 игры · 67%  …».
/// Возвращает место и текст кнопки «↺ 3» — её рисует [`met_button`]; `None` — кнопки нет.
fn row(
    ui: &egui::Ui,
    rect: Rect,
    player: &LobbyPlayer,
    smurf: bool,
    hovered: bool,
    view: View,
    columns: &[f32],
) -> Option<(Rect, Arc<Galley>)> {
    let painter = ui.painter_at(rect);
    // Пати: строка подкрашена цветом группы, слева — полоска того же цвета. У вас, если вы
    // не в пати, — своя янтарная полоска.
    let premade = player.premade.as_ref().map(|p| PREMADE_COLORS[p.group % PREMADE_COLORS.len()]);
    if let Some(color) = premade {
        painter.rect_filled(rect, 0, theme::alpha(color, 20));
    }
    if let Some(color) = premade.or(player.is_self.then_some(theme::ACCENT)) {
        painter.rect_filled(Rect::from_min_size(rect.min, vec2(3.0, rect.height())), 0, color);
    }
    if hovered {
        painter.rect_filled(rect, 0, white(7));
    }

    let champion = match &player.champion {
        Some(name) => vec![(name.to_lowercase(), theme::TEXT)],
        // Кого клиент скрывает, те могли уже и выбрать: мы не знаем, на каком они месте.
        None if view.picking && player.cell_id.is_some() => hint("не выбран"),
        None => hint("—"),
    };
    let cells: [Vec<Part>; 7] = [
        vec![(player.position.map_or_else(|| "—".to_string(), lane_name), theme::TEXT_MUTED)],
        Vec::new(), // ник — см. ниже
        champion,
        queue_rank(player, view.queue),
        on_champion(player),
        last_games(player),
        usual(player),
    ];
    let mut button = None;
    let mut left = rect.left() + INSET;
    for (index, (cell, width)) in cells.iter().zip(columns).enumerate() {
        let room = (width - CELL_GAP).max(CELL_GAP);
        let draw = |x: f32, galley: Arc<Galley>| {
            let end = x + galley.size().x;
            painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT);
            end
        };
        if index == NAME_COLUMN {
            let NameCell { nick, chip, marks } = name_cell(&painter, player, smurf, room);
            let mut x = draw(left, nick);
            if let Some(label) = chip {
                let end = x + NameCell::chip_room(Some(&label));
                let place = Rect::from_x_y_ranges(
                    (x + CHIP_GAP)..=end,
                    (rect.center().y - CHIP_HEIGHT / 2.0)..=(rect.center().y + CHIP_HEIGHT / 2.0),
                );
                button = Some((place, label));
                x = end;
            }
            draw(x, marks);
        } else {
            let mut cell = colored(cell);
            cell.wrap = TextWrapping::truncate_at_width(room);
            draw(left, painter.layout_job(cell));
        }
        left += width;
    }
    button
}

/// «лобби · выбор чемпионов    найдено 4/5  [✓] автопринятие» и строка пояснения под ним.
fn header(ui: &mut egui::Ui, state: &LobbyState, found: usize, auto_accept: &mut bool) {
    let (phase, subtitle) = match state.phase {
        LobbyPhase::NoClient => (None, "клиент League не запущен"),
        LobbyPhase::Idle => (None, "вы не в лобби"),
        LobbyPhase::Party => (Some("группа"), "игроки, которые сейчас с вами в группе"),
        LobbyPhase::Queue => (Some("поиск игры"), "клиент подбирает игру вашей группе"),
        LobbyPhase::ChampSelect => (
            Some("выбор чемпионов"),
            if found < state.players.len() || found == 0 {
                "ищу имена союзников…"
            } else if state.players.iter().any(|p| p.hidden) {
                "союзники определены; их чемпионы, линии и последние игры появятся на экране загрузки"
            } else {
                "союзники определены"
            },
        ),
        LobbyPhase::InGame => (
            Some("игра идёт"),
            if state.players.is_empty() && state.enemies.is_empty() {
                "клиент League в игре"
            } else {
                "ранг, игры на этом чемпионе, форма и привычки — по последним 20 играм"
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
            "Клиент ещё не назвал игроков обеих команд. В некоторых режимах он их и не \
             называет — тогда здесь появится уже следующее лобби.",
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

/// «алмаз II 64lp · 52% из 212» — винрейт и все игры в очереди; «алмаз II 64lp · 119W»,
/// если поражения неизвестны (чужие аккаунты без Riot API-ключа: клиент их скрывает).
pub(crate) fn rank_cell(stats: Option<Option<&RankedStats>>) -> (String, Color32) {
    match stats {
        None => ("—".into(), theme::TEXT_HINT),
        Some(None) => ("без ранга".into(), theme::TEXT_HINT),
        Some(Some(s)) => {
            let extra = match (s.winrate(), s.games()) {
                (Some(wr), Some(games)) => format!(" · {wr:.0}% из {games}"),
                _ => format!(" · {}W", s.wins),
            };
            (format!("{}{extra}", terminal::rank_text(s)), theme::tier_color(Some(s.tier)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lobby::{PlayerProfile, Premade};
    use crate::riot::{Division, MatchSummary, PlayerStats, RankedQueues, Tier};

    fn text(parts: &[Part]) -> String {
        parts.iter().map(|(text, _)| text.as_str()).collect()
    }

    fn rank(tier: Tier, lp: i32) -> RankedStats {
        RankedStats {
            tier,
            division: Division::One,
            lp,
            wins: 63,
            losses: Some(55),
        }
    }

    /// Обычный мидер с рангом только в solo/duo; сейчас он на линии `position`.
    fn player(name: &str, position: Option<Position>) -> LobbyPlayer {
        LobbyPlayer {
            puuid: name.into(),
            riot_id: RiotId::parse(&format!("{name}#RU1")).ok(),
            position,
            champion_id: 238,
            champion: Some("Зед".into()),
            profile: Loaded::Ready(PlayerProfile {
                profile_icon_id: 1,
                summoner_level: 187,
                ranked: RankedQueues {
                    solo: Some(rank(Tier::Platinum, 40)),
                    flex: None,
                },
            }),
            history: Loaded::Ready(PlayHistory {
                form: RecentForm {
                    games: 20,
                    wins: 12,
                    kills: 100,
                    deaths: 50,
                    assists: 70,
                    champion_games: 8,
                    champion_wins: 6,
                    streak: 3,
                },
                habits: Habits {
                    lanes: vec![(Position::Middle, 15), (Position::Top, 3)],
                    champions: vec![("Зед".into(), 8), ("Акали".into(), 5)],
                },
                games: Vec::new(),
            }),
            ..LobbyPlayer::default()
        }
    }

    fn met(with: u32) -> Encounters {
        Encounters {
            with,
            with_wins: 1,
            against: 2,
            last_at: unix_now(),
            last_account: "Main#RU1".into(),
            ..Encounters::default()
        }
    }

    /// Те же встречи, но с играми, которые можно открыть.
    fn met_with_games(with: u32) -> Encounters {
        let game = MetGame {
            account_id: 1,
            account: "Main#RU1".into(),
            same_team: true,
            won: true,
            champion: "Ари".into(),
            summary: MatchSummary {
                id: "RU_1".into(),
                win: true,
                remake: false,
                queue_id: 420,
                played_at: unix_now(),
                duration_secs: 1800,
                stats_version: 0,
                me: PlayerStats::default(),
            },
        };
        Encounters { recent: vec![game], ..met(with) }
    }

    #[test]
    fn marks_and_notes() {
        let mut pal = player("Pal", Some(Position::Middle));
        assert!(marks(&pal, false).is_empty() && notes(&pal, None).is_empty());
        pal.is_self = true;
        pal.met = Some(met(1));
        assert_eq!(text(&marks(&pal, true)), " (вы) ↺3 смурф?");
        let two = notes(&pal, Some("Похоже на смурфа: уровень 30."));
        assert_eq!(two.len(), 2);
        assert!(two[0].contains("Main#RU1") && two[0].contains("сегодня"), "{}", two[0]);
        // Игры можно открыть — вместо метки и пояснения будет кнопка.
        let friend = LobbyPlayer { met: Some(met_with_games(1)), ..player("Friend", None) };
        assert!(marks(&friend, false).is_empty() && notes(&friend, None).is_empty());
        // Мидера поставили на бот — ещё одно пояснение.
        pal.position = Some(Position::Bottom);
        let off_lane = notes(&pal, None).pop().unwrap();
        assert_eq!(off_lane, "Сейчас на линии «бот», хотя обычно играет «мид»: 15 из 18 последних игр.");
    }

    /// Ник бывает длинным, а пометок — две: сокращается ник, пометки видны целиком.
    #[test]
    fn long_nick_never_hides_marks() {
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut long = player("Шестнадцать Букв", None);
            long.met = Some(met_with_games(10));
            for column in [TIGHT[NAME_COLUMN], ROOMY[NAME_COLUMN]] {
                let width = column - CELL_GAP;
                let NameCell { nick, chip, marks } = name_cell(ui.painter(), &long, true, width);
                assert!(!marks.elided && marks.text() == " смурф?");
                assert_eq!(chip.as_ref().map(|c| c.text()), Some("↺ 12"));
                let used = nick.size().x + NameCell::chip_room(chip.as_ref()) + marks.size().x;
                assert!(used <= width + 0.5, "ширина {width}");
            }
            let cell = name_cell(ui.painter(), &long, true, TIGHT[NAME_COLUMN] - CELL_GAP);
            assert!(cell.nick.elided, "в узком окне длинный ник сокращается");
        })
        .drop_without_applying_deltas();
    }

    /// Щелчок по строке в любом месте открывает op.gg, и только по кнопке — общие игры.
    /// Щелчок мимо открытого меню лишь закрывает его.
    #[test]
    fn only_the_button_opens_shared_games() {
        let team = [LobbyPlayer { met: Some(met_with_games(1)), ..player("Pal", None) }];
        let frame = |ctx: &egui::Context, events: Vec<egui::Event>| {
            let mut result = (LobbyAction::None, 0.0);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1068.0, 700.0))),
                events,
                ..egui::RawInput::default()
            };
            ctx.run_ui(input, |ui| {
                let view = View {
                    queue: Queue::Solo,
                    picking: false,
                    region: Some(Region::Ru),
                    menu_open: egui::Popup::is_any_open(ui.ctx()),
                };
                team_table(ui, "команда", theme::TEXT, &team, view, &mut result.0);
                result.1 = ui.min_rect().bottom() - ROW_HEIGHT / 2.0;
            })
            .drop_without_applying_deltas();
            result
        };
        let click = |ctx: &egui::Context, x: f32| {
            let pos = pos2(x, frame(ctx, Vec::new()).1);
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(ctx, vec![egui::Event::PointerMoved(pos)]);
            frame(ctx, vec![button(true)]);
            let profile = matches!(frame(ctx, vec![button(false)]).0, LobbyAction::OpenedProfile);
            (profile, egui::Popup::is_any_open(ctx))
        };

        let mut buttons = Vec::new();
        for step in 1..100 {
            let x = step as f32 * 10.0;
            let ctx = egui::Context::default();
            match click(&ctx, x) {
                (true, false) => {}
                (false, true) => buttons.push((ctx, x)),
                other => panic!("x = {x}: {other:?}"),
            }
        }
        // Кнопка — узкая полоска в колонке ника.
        assert!((2..=6).contains(&buttons.len()), "{}", buttons.len());
        for (ctx, x) in &buttons {
            assert!((INSET + ROOMY[0]..INSET + ROOMY[0] + ROOMY[1]).contains(x), "{x}");
            assert_eq!(click(ctx, 20.0), (false, false), "первый щелчок мимо закрывает меню");
            assert_eq!(click(ctx, 20.0), (true, false), "следующий открывает op.gg");
        }
    }

    /// В таблице общих игр исход, чемпион и режим видны целиком.
    #[test]
    fn shared_games_fit_their_columns() {
        let ctx = egui::Context::default();
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let mode = MET_WIDTH - MET_BAR - MET_COLUMNS.iter().sum::<f32>();
            for (text, column) in [
                ("30 дн. назад", MET_COLUMNS[0]),
                ("поражение", MET_COLUMNS[1]),
                ("вместе", MET_COLUMNS[2]),
                ("нуну и виллумп", MET_COLUMNS[3]),
                ("ранговая соло/дуо", mode),
                ("обычная (вслепую)", mode),
            ] {
                let width = ui.painter().layout_no_wrap(text.into(), theme::mono(11.5), theme::TEXT).size().x;
                assert!(width <= column - MET_GAP, "{text}: {width} > {}", column - MET_GAP);
            }
        })
        .drop_without_applying_deltas();
    }

    #[test]
    fn columns_fit_the_window() {
        // Самое узкое окно, обычное, последнее без «обычно играет», первое с ним, широкое.
        for (available, count) in [(908.0, 6), (1068.0, 6), (1333.0, 6), (1334.0, 7), (1888.0, 7)] {
            let widths = columns(available);
            assert_eq!(widths.len(), count, "{available}");
            assert!((widths.iter().sum::<f32>() + INSET - available).abs() < 0.1, "{available}: {widths:?}");
            assert!(widths.iter().zip(TIGHT).all(|(width, least)| *width >= least), "{available}: {widths:?}");
        }
        assert_eq!(columns(1888.0)[..6], ROOMY);
    }

    /// Пока данные грузятся — «загружаю…»; не загрузились — «нет данных», а не вечное ожидание.
    #[test]
    fn cells_tell_waiting_from_failed() {
        let cells = |p: &LobbyPlayer| {
            let cells = [queue_rank(p, Queue::Solo), on_champion(p), last_games(p), usual(p)];
            cells.map(|cell| text(&cell)).join(" | ")
        };
        let mut one = player("One", Some(Position::Middle));
        assert_eq!(
            cells(&one),
            "платина I 40lp · 53% из 118 | 8 игр · 75% | 60% из 20 · kda 3.4 · ▲3 | мид · зед 8 · акали 5"
        );
        one.history = Loaded::Waiting;
        assert!(cells(&one).ends_with("| … | загружаю… | …"));
        one.history = Loaded::Failed;
        assert!(cells(&one).ends_with("| нет данных | — | —"));
        one.history = Loaded::Ready(PlayHistory::default());
        assert!(cells(&one).ends_with("| нет игр | — | —"));
        one.profile = Loaded::Waiting;
        assert!(cells(&one).starts_with("… |"));
        one.profile = Loaded::Failed;
        assert!(cells(&one).starts_with("нет данных |"));
        // Скрытый союзник в выборе чемпионов: только ранг, ничего не «загружается».
        let ally = LobbyPlayer {
            hidden: true,
            champion_id: 0,
            history: Loaded::Waiting,
            ..player("Ally", None)
        };
        assert_eq!(cells(&ally), "платина I 40lp · 53% из 118 | — | — | —");
        assert_eq!(cells(&LobbyPlayer::default()), "— | — | — | —");
    }

    /// Во флексе — ранг флекса; если его нет — приглушённо solo, а подробно он в подсказке.
    #[test]
    fn rank_of_the_other_queue_is_marked() {
        let solo_only = player("One", None);
        let cell = queue_rank(&solo_only, Queue::Flex);
        assert_eq!(cell, [("solo: платина I 40lp".to_string(), theme::TEXT_MUTED)]);
        let shown = |queue| -> Vec<String> {
            facts(&solo_only, queue).into_iter().map(|(name, value)| format!("{name}: {value}")).collect()
        };
        assert_eq!(
            shown(Queue::Flex),
            [
                "solo/duo 5×5: платина I 40lp · 53% из 118",
                "уровень: 187",
                "линии: мид 15 · топ 3",
                "чаще всего: зед 8 · акали 5",
            ]
        );
        assert_eq!(shown(Queue::Solo)[0], "flex 5×5: без ранга");
        assert!(facts(&LobbyPlayer::default(), Queue::Solo).is_empty());
    }

    #[test]
    fn usual_lane_turns_amber_when_off_lane() {
        let Loaded::Ready(history) = player("One", None).history else { unreachable!() };
        let color = |now| habits_text(&history.habits, now)[0].1;
        assert_eq!(color(Some(Position::Bottom)), theme::AMBER_TEXT);
        assert_eq!(color(Some(Position::Middle)), theme::TEXT_MUTED);
        assert_eq!(color(None), theme::TEXT_MUTED);
        // Ни одного чемпиона дважды, линия неизвестна.
        assert_eq!(text(&habits_text(&Habits::default(), None)), "разные чемпионы");
    }

    #[test]
    fn summary_names_only_what_is_known() {
        let summary = |rank, winrate| summary_text(TeamSummary { rank, winrate });
        assert_eq!(
            summary(Some(2010), Some(54)).as_deref(),
            Some("в среднем изумруд IV · 54% побед в последних играх")
        );
        assert_eq!(summary(Some(2900), None).as_deref(), Some("в среднем мастер"));
        assert_eq!(summary(None, Some(54)).as_deref(), Some("в среднем 54% побед в последних играх"));
        assert_eq!(summary(None, None), None);
    }

    /// Вкладка рисуется без паники на всех этапах и при любой ширине окна.
    #[test]
    fn page_draws_at_every_stage() {
        let ctx = egui::Context::default();
        let draw = |state: &LobbyState, schedule: &[ClashDay], width: f32| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(width, 700.0))),
                ..egui::RawInput::default()
            };
            ctx.run_ui(input, |ui| {
                show(ui, state, Some(Region::Ru), schedule, &mut false, &mut DraftPanel::default());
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
        let empty = |phase| LobbyState { phase, ..LobbyState::default() };
        draw(&empty(LobbyPhase::NoClient), &[day.clone(), ClashDay { registered: true, ..day }], 908.0);
        draw(&empty(LobbyPhase::InGame), &[], 908.0);

        let premade = |group| Some(Premade { group, mates: vec![("Mate на Ари".into(), 3)] });
        let team = vec![
            LobbyPlayer { is_self: true, ..player("Me", Some(Position::Bottom)) },
            LobbyPlayer { met: Some(met_with_games(1)), premade: premade(1), ..player("Pal", Some(Position::Middle)) },
            LobbyPlayer { history: Loaded::Failed, ..player("Failed", None) },
            LobbyPlayer { hidden: true, history: Loaded::Waiting, ..player("Hidden", None) },
            LobbyPlayer::new("waiting".into()),
            LobbyPlayer::default(),
        ];
        for width in [200.0, 908.0, 1068.0, 1888.0] {
            for phase in [LobbyPhase::Party, LobbyPhase::Queue, LobbyPhase::ChampSelect, LobbyPhase::InGame] {
                let state = LobbyState {
                    phase,
                    queue_id: 440,
                    players: team.clone(),
                    enemies: if phase == LobbyPhase::InGame { team.clone() } else { Vec::new() },
                    problem: Some(crate::error::AppError::LcuNotReady),
                    ..LobbyState::default()
                };
                draw(&state, &[], width);
            }
        }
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
        assert_eq!(champion_form(&form(20, 0, 0)), ("0 из 20".into(), theme::AMBER_TEXT));
        assert_eq!(champion_form(&form(20, 12, 9)), ("12 игр · 75%".into(), theme::ACCENT_TEXT));
        assert_eq!(champion_form(&form(20, 2, 1)).0, "2 игры · 50%");
        assert_eq!(champion_form(&form(20, 11, 7)).0, "11 игр · 64%", "63,6 — это 64");
    }

    #[test]
    fn enemies_are_the_target_for_keys() {
        let mut state = LobbyState {
            players: vec![player("Союзник", None)],
            ..LobbyState::default()
        };
        assert_eq!(riot_ids(&state)[0].game_name, "Союзник");
        state.enemies = vec![player("Враг", None)];
        assert_eq!(riot_ids(&state)[0].game_name, "Враг");
    }
}
