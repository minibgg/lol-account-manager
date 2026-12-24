//! История ранга в интерфейсе: график ранга и окно «История ранга».

use eframe::egui::{self, Align, Align2, Color32, FontId, Layout, Margin, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2, pos2, vec2};

use crate::history::{self, APEX_BASE, DAY, Progress, Queue, RankPoint, StepGames};
use crate::riot::{MatchSummary, RankedStats};
use crate::storage::{Account, AccountId, unix_now};
use crate::ui::account_card;
use crate::ui::format;
use crate::ui::image_store::ImageStore;
use crate::ui::theme::{self, Weight, alpha, white};
use crate::ui::widgets::{self, Icon, IconButton, Segment, Tone};

const DIALOG_WIDTH: f32 = 660.0;

/// Период графика в окне истории.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Period {
    Week,
    Month,
    All,
}

impl Period {
    pub fn days(self) -> i64 {
        match self {
            Self::Week => 7,
            Self::Month => 30,
            Self::All => history::HISTORY_DAYS,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Week => "7 дней",
            Self::Month => "30 дней",
            Self::All => "120 дней",
        }
    }
}

/// Цвет изменения LP: рост — зелёный, падение — красный.
pub fn lp_color(lp: i32) -> Color32 {
    match lp {
        0 => theme::TEXT_MUTED,
        lp if lp > 0 => theme::GREEN_TEXT,
        _ => theme::RED_TEXT,
    }
}

/// «+34», «−7», «±0» — коротко, для подписей на графике.
fn short_lp(lp: i32) -> String {
    history::signed_lp(lp).trim_end_matches(" LP").to_string()
}

// ----- График ---------------------------------------------------------------------

/// Подпись полосы графика, которая начинается на высоте `value`.
fn band_label(value: i32, step: i32) -> String {
    if value >= APEX_BASE {
        format!("{} LP", value - APEX_BASE)
    } else if step >= 400 {
        history::division_at(value).0.label_ru().to_string()
    } else {
        history::division_label(value)
    }
}

/// График ранга: полосы дивизионов с подписями слева, линия с заливкой, точки изменений.
/// `detailed` — подписи времени снизу и ранг в точке при наведении.
pub fn chart(
    ui: &mut egui::Ui,
    history: &[RankPoint],
    queue: Queue,
    since: i64,
    now: i64,
    size: Vec2,
    detailed: bool,
) {
    const LABELS: f32 = 82.0;
    let axis = if detailed { 18.0 } else { 2.0 };
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter_at(rect);
    let plot = Rect::from_min_max(
        pos2(rect.left() + LABELS, rect.top() + 4.0),
        pos2(rect.right() - 6.0, rect.bottom() - axis),
    );
    painter.rect_filled(plot, 6, white(4));

    // Ось X — по записям, а не по времени: иначе игры одного вечера слипаются у правого
    // края. Первая точка — последняя запись до периода (с какого ранга он начался).
    let in_queue: Vec<&RankPoint> = history.iter().filter(|p| p.queue == queue).collect();
    let first = in_queue.iter().position(|p| p.taken_at >= since).unwrap_or(in_queue.len());
    if first == in_queue.len() {
        painter.text(
            plot.center(),
            Align2::CENTER_CENTER,
            "Пока нет изменений за этот период",
            FontId::proportional(12.0),
            theme::TEXT_HINT,
        );
        return;
    }
    // (запись, предыдущая запись того же сезона, высота на «лестнице»)
    let entries: Vec<(&RankPoint, Option<&RankPoint>, i32)> = (first.saturating_sub(1)..in_queue.len())
        .map(|i| {
            let point = in_queue[i];
            let previous = i
                .checked_sub(1)
                .map(|j| in_queue[j])
                .filter(|previous| history::same_season(&previous.stats, &point.stats));
            (point, previous, history::ladder(&point.stats))
        })
        .collect();

    // Диапазон по вертикали — целыми дивизионами (или тирами, если разброс большой).
    let min = entries.iter().map(|e| e.2).min().unwrap_or(0);
    let max = entries.iter().map(|e| e.2).max().unwrap_or(0);
    let step = if max - min > 600 { 400 } else { 100 };
    let lo = (min - 8).max(0).div_euclid(step) * step;
    let hi = (max + 8 + step - 1).div_euclid(step) * step;
    let y = |v: i32| plot.bottom() - (v - lo) as f32 / (hi - lo) as f32 * plot.height();

    // Полосы дивизионов: чуть подкрашены цветом тира, подпись — по центру полосы.
    let mut band = lo;
    while band < hi {
        let top = y(band + step);
        let bottom = y(band);
        let tier = history::division_at(band).0;
        let color = theme::tier_color(Some(tier));
        let band_rect = Rect::from_x_y_ranges(plot.x_range(), top..=bottom);
        painter.rect_filled(band_rect, 0, alpha(color, 8));
        painter.hline(plot.x_range(), bottom, Stroke::new(1.0, white(12)));
        if bottom - top >= 12.0 {
            painter.text(
                pos2(rect.left(), (top + bottom) / 2.0),
                Align2::LEFT_CENTER,
                band_label(band, step),
                FontId::proportional(10.5),
                alpha(color, 200),
            );
        }
        band += step;
    }

    // Точки — с равным шагом; отступ по краям, чтобы крайние кружки не обрезались.
    const PAD: f32 = 8.0;
    let n = entries.len();
    let x = |i: usize| {
        if n == 1 {
            plot.center().x
        } else {
            plot.left() + PAD + i as f32 / (n - 1) as f32 * (plot.width() - 2.0 * PAD)
        }
    };
    let points: Vec<Pos2> = entries.iter().enumerate().map(|(i, e)| pos2(x(i), y(e.2))).collect();
    let changes: Vec<(&RankPoint, Option<&RankPoint>, Pos2)> =
        entries.iter().zip(&points).map(|(e, pos)| (e.0, e.1, *pos)).collect();

    // Начало сегодняшнего дня — пунктир между вчерашней и первой сегодняшней точкой.
    let today = format::local_day(now);
    if let Some(i) = entries.iter().position(|e| format::local_day(e.0.taken_at) == today).filter(|&i| i > 0) {
        let sx = (points[i - 1].x + points[i].x) / 2.0;
        painter.extend(egui::Shape::dashed_line(
            &[pos2(sx, plot.top()), pos2(sx, plot.bottom())],
            Stroke::new(1.0, white(46)),
            3.0,
            3.0,
        ));
        if detailed {
            painter.text(
                pos2(sx + 5.0, plot.top() + 4.0),
                Align2::LEFT_TOP,
                "сегодня",
                FontId::proportional(10.0),
                theme::TEXT_MUTED,
            );
        }
    }

    // Заливка под линией: от цвета линии к прозрачному у нижнего края.
    let line_color = theme::ACCENT_LIGHT;
    if n > 1 {
        let mut mesh = egui::Mesh::default();
        for (index, point) in points.iter().enumerate() {
            mesh.colored_vertex(*point, alpha(line_color, 46));
            mesh.colored_vertex(pos2(point.x, plot.bottom()), alpha(line_color, 0));
            if index > 0 {
                let i = index as u32 * 2;
                mesh.add_triangle(i - 2, i - 1, i);
                mesh.add_triangle(i - 1, i + 1, i);
            }
        }
        painter.add(egui::Shape::mesh(mesh));
        painter.line(points.clone(), Stroke::new(2.0, line_color));
    }

    // Точки изменений: рост — зелёная, падение — красная; первая (начало периода) и первая
    // в новом сезоне — цветом линии. Если точки совсем тесные, кружки не рисуем — остаётся
    // линия.
    if n == 1 || x(1) - x(0) >= 7.0 {
        for (index, (point, previous, pos)) in changes.iter().enumerate() {
            let delta = previous.map_or(0, |prev| history::ladder(&point.stats) - history::ladder(&prev.stats));
            let color = match delta {
                _ if index == 0 => theme::ACCENT_LIGHT,
                d if d > 0 => theme::GREEN,
                d if d < 0 => theme::RED,
                _ => theme::ACCENT_LIGHT,
            };
            painter.circle_filled(*pos, 3.2, theme::CARD);
            painter.circle_stroke(*pos, 3.2, Stroke::new(1.6, color));
        }
    }

    if !detailed {
        return;
    }
    // Подписи снизу: когда была первая и последняя запись.
    let edge = |e: &(&RankPoint, Option<&RankPoint>, i32)| format::relative_time(e.0.taken_at);
    let font = FontId::proportional(10.0);
    painter.text(pos2(plot.left(), plot.bottom() + 4.0), Align2::LEFT_TOP, edge(&entries[0]), font.clone(), theme::TEXT_HINT);
    if n > 1 {
        painter.text(pos2(plot.right(), plot.bottom() + 4.0), Align2::RIGHT_TOP, edge(&entries[n - 1]), font, theme::TEXT_HINT);
    }

    // Наведение: ближайшая точка изменения по горизонтали.
    let Some(pointer) = response.hover_pos() else {
        return;
    };
    let nearest = changes
        .iter()
        .min_by(|a, b| (a.2.x - pointer.x).abs().total_cmp(&(b.2.x - pointer.x).abs()))
        .filter(|c| (c.2.x - pointer.x).abs() < 24.0);
    if let Some((point, previous, pos)) = nearest {
        painter.vline(pos.x, plot.y_range(), Stroke::new(1.0, white(40)));
        painter.circle_filled(*pos, 4.5, theme::ACCENT_LIGHT);
        let stats = &point.stats;
        let delta = previous.map(|prev| Progress::between(&prev.stats, stats));
        response.on_hover_ui_at_pointer(|ui| {
            ui.label(
                RichText::new(format!("{} · {} LP", stats.rank_label(), stats.lp))
                    .size(12.0)
                    .semibold()
                    .color(theme::tier_color(Some(stats.tier))),
            );
            if let Some(delta) = delta {
                ui.label(
                    RichText::new(format!("{} · {}", history::signed_lp(delta.lp), delta.record()))
                        .size(11.5)
                        .color(lp_color(delta.lp)),
                );
            }
            ui.label(RichText::new(format::relative_time(point.taken_at)).size(11.0).color(theme::TEXT_MUTED));
        });
    }
}

// ----- График «LP за игру» -----------------------------------------------------------

/// Одно изменение ранга на графике «LP за игру».
struct LpBar<'a> {
    point: &'a RankPoint,
    progress: Progress,
    /// Повышение (true) или понижение (false) дивизиона; `None` — дивизион тот же.
    promotion: Option<bool>,
    /// Игра, давшая это изменение, если она одна и есть среди последних игр аккаунта.
    game: Option<&'a MatchSummary>,
}

/// Игра, закончившаяся между двумя записями истории, — если она там ровно одна.
fn single_game(games: &[MatchSummary], queue: Queue, from: i64, to: i64) -> Option<&MatchSummary> {
    let mut found = games.iter().filter(|g| {
        let ended = g.played_at + i64::from(g.duration_secs);
        !g.remake && Queue::from_queue_id(g.queue_id) == Some(queue) && ended > from && ended <= to
    });
    let game = found.next()?;
    found.next().is_none().then_some(game)
}

/// Штриховка — изменение сразу за несколько игр.
fn hatched(painter: &egui::Painter, rect: Rect, color: Color32) {
    painter.rect_filled(rect, 2, alpha(color, 90));
    let clipped = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
    let mut offset = -rect.height();
    while offset < rect.width() {
        clipped.line_segment(
            [pos2(rect.left() + offset, rect.bottom()), pos2(rect.left() + offset + rect.height(), rect.top())],
            Stroke::new(1.5, color),
        );
        offset += 5.0;
    }
}

/// Столбики «сколько LP дали или сняли» по каждому изменению ранга за период, по порядку:
/// вверх — зелёные, вниз — красные; пунктир — среднее за победу и за поражение;
/// штриховка — несколько игр сразу; золотая черта на конце — повышение. Под графиком — легенда.
fn lp_chart(ui: &mut egui::Ui, history: &[RankPoint], games: &[MatchSummary], queue: Queue, since: i64, size: Vec2) {
    const LABELS: f32 = 44.0;
    const AXIS: f32 = 18.0;
    const LEGEND: f32 = 22.0;
    let (rect, response) = ui.allocate_exact_size(size + vec2(0.0, LEGEND), Sense::hover());
    let painter = ui.painter_at(rect);
    let plot = Rect::from_min_max(
        pos2(rect.left() + LABELS, rect.top() + 4.0),
        pos2(rect.right() - 6.0, rect.top() + size.y - AXIS),
    );
    painter.rect_filled(plot, 6, white(4));

    let mut bars: Vec<LpBar> = history::steps(history, queue)
        .into_iter()
        .rev()
        .filter(|(_, point)| point.taken_at >= since)
        .map(|(previous, point)| {
            let change = history::RankChange {
                queue,
                before: Some(previous.stats.clone()),
                after: point.stats.clone(),
            };
            LpBar {
                point,
                progress: Progress::between(&previous.stats, &point.stats),
                promotion: change.promotion(),
                game: single_game(games, queue, previous.taken_at, point.taken_at),
            }
        })
        .collect();
    if bars.is_empty() {
        painter.text(
            plot.center(),
            Align2::CENTER_CENTER,
            "Пока нет изменений за этот период",
            FontId::proportional(12.0),
            theme::TEXT_HINT,
        );
        return;
    }
    // Не тоньше 6 px на столбик: если все не помещаются — только последние.
    let fit = ((plot.width() / 6.0) as usize).max(1);
    if bars.len() > fit {
        bars = bars.split_off(bars.len() - fit);
    }

    let progresses: Vec<Progress> = bars.iter().map(|b| b.progress.clone()).collect();
    let (win, loss) = history::lp_averages(&progresses);
    // Шкала — круглыми десятками, симметрично вокруг нуля.
    let max = bars.iter().map(|b| b.progress.lp.abs()).max().unwrap_or(0).max(10);
    let max = (max + 9) / 10 * 10;
    let zero = plot.center().y;
    let y = |lp: i32| zero - lp as f32 / max as f32 * (plot.height() / 2.0 - 4.0);
    for (value, text) in [(max, format!("+{max}")), (0, "0".to_string()), (-max, format!("−{max}"))] {
        painter.text(
            pos2(plot.left() - 8.0, y(value)),
            Align2::RIGHT_CENTER,
            text,
            FontId::proportional(10.5),
            theme::TEXT_HINT,
        );
    }
    painter.hline(plot.x_range(), zero, Stroke::new(1.0, white(46)));
    for (average, line, text_color, below) in [
        (win, theme::GREEN, theme::GREEN_TEXT, false),
        (loss, theme::RED, theme::RED_TEXT, true),
    ] {
        let Some((lp, _)) = average else {
            continue;
        };
        let at = y(lp);
        painter.extend(egui::Shape::dashed_line(
            &[pos2(plot.left(), at), pos2(plot.right(), at)],
            Stroke::new(1.0, alpha(line, 115)),
            4.0,
            3.0,
        ));
        let (anchor, shift) = if below { (Align2::RIGHT_TOP, 2.0) } else { (Align2::RIGHT_BOTTOM, -2.0) };
        painter.text(
            pos2(plot.right() - 4.0, at + shift),
            anchor,
            format!("ср. {}", short_lp(lp)),
            FontId::proportional(10.0),
            text_color,
        );
    }

    let step = plot.width() / bars.len() as f32;
    let width = (step * 0.6).clamp(3.0, 16.0);
    let pointer = response.hover_pos().filter(|p| plot.x_range().contains(p.x));
    let mut hovered = None;
    for (index, bar) in bars.iter().enumerate() {
        let x = plot.left() + step * (index as f32 + 0.5);
        let lp = bar.progress.lp;
        // ±0 — тонкая черта, чтобы изменение без LP тоже было видно.
        let (top, bottom) = if lp >= 0 { (y(lp).min(zero - 2.0), zero) } else { (zero, y(lp).max(zero + 2.0)) };
        let bar_rect = Rect::from_x_y_ranges(x - width / 2.0..=x + width / 2.0, top..=bottom);
        let color = match lp {
            1.. => theme::GREEN,
            0 => theme::TEXT_MUTED,
            _ => theme::RED,
        };
        if bar.progress.step_games() == StepGames::Several {
            hatched(&painter, bar_rect, color);
        } else {
            painter.rect_filled(bar_rect, 2, color);
        }
        if bar.promotion == Some(true) {
            let cap = if lp >= 0 { bar_rect.top() } else { bar_rect.bottom() };
            painter.hline(bar_rect.x_range(), cap, Stroke::new(2.0, theme::ACCENT));
        }
        if pointer.is_some_and(|p| (p.x - x).abs() <= step / 2.0) {
            hovered = Some((bar, x, bar_rect));
        }
    }

    // Время первого и последнего столбика (столбики идут по порядку, а не по времени).
    if let (Some(first), Some(last)) = (bars.first(), bars.last()) {
        let font = FontId::proportional(10.0);
        let axis_y = plot.bottom() + 4.0;
        painter.text(pos2(plot.left(), axis_y), Align2::LEFT_TOP, format::relative_time(first.point.taken_at), font.clone(), theme::TEXT_HINT);
        painter.text(pos2(plot.right(), axis_y), Align2::RIGHT_TOP, format::relative_time(last.point.taken_at), font, theme::TEXT_HINT);
    }

    // Легенда.
    let legend_y = rect.bottom() - LEGEND / 2.0;
    let mut x = plot.left();
    for (kind, text) in [(0, "одна игра"), (1, "несколько игр подряд (приложение было закрыто)"), (2, "повышение")] {
        let swatch = Rect::from_center_size(pos2(x + 5.0, legend_y), vec2(10.0, 10.0));
        match kind {
            0 => {
                painter.rect_filled(swatch, 2, theme::GREEN);
            }
            1 => hatched(&painter, swatch, theme::GREEN),
            _ => {
                painter.hline(swatch.x_range(), legend_y, Stroke::new(2.0, theme::ACCENT));
            }
        }
        let galley = painter.layout_no_wrap(text.to_string(), FontId::proportional(11.0), theme::TEXT_MUTED);
        let text_width = galley.size().x;
        painter.galley(pos2(x + 16.0, legend_y - galley.size().y / 2.0), galley, theme::TEXT_MUTED);
        x += 16.0 + text_width + 18.0;
    }

    // Наведение: столбик под курсором — рамка, черта и подсказка.
    let Some((bar, x, bar_rect)) = hovered else {
        return;
    };
    painter.vline(x, plot.y_range(), Stroke::new(1.0, white(40)));
    painter.rect_stroke(bar_rect.expand(2.0), 3, Stroke::new(1.0, theme::ACCENT_LIGHT), StrokeKind::Outside);
    response.on_hover_ui_at_pointer(|ui| {
        let stats = &bar.point.stats;
        ui.label(
            RichText::new(format!("{} · {} LP", stats.rank_label(), stats.lp))
                .size(12.0)
                .semibold()
                .color(theme::tier_color(Some(stats.tier))),
        );
        let what = step_text(&bar.progress);
        ui.label(
            RichText::new(format!("{} · {what}", history::signed_lp(bar.progress.lp)))
                .size(11.5)
                .color(lp_color(bar.progress.lp)),
        );
        if let Some(game) = bar.game {
            ui.label(RichText::new(format!("{} · {}", game.me.champion, game.kda())).size(11.0).color(theme::TEXT_MUTED));
        }
        match bar.promotion {
            Some(true) => {
                ui.label(RichText::new("Повышение").size(11.0).color(theme::ACCENT_TEXT));
            }
            Some(false) => {
                ui.label(RichText::new("Понижение").size(11.0).color(theme::RED_TEXT));
            }
            None => {}
        }
        ui.label(RichText::new(format::relative_time(bar.point.taken_at)).size(11.0).color(theme::TEXT_MUTED));
    });
}

// ----- Окно «История ранга» ---------------------------------------------------------

/// Что показывает окно истории: ранг по времени или сколько LP давали за каждую игру.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartView {
    Rank,
    Lp,
}

/// Открытое окно истории.
pub struct HistoryDialog {
    pub account: AccountId,
    pub queue: Queue,
    pub period: Period,
    pub view: ChartView,
}

impl HistoryDialog {
    pub fn new(account: AccountId, queue: Queue) -> Self {
        Self {
            account,
            queue,
            period: Period::Month,
            view: ChartView::Rank,
        }
    }

    /// Возвращает true, если окно закрыли.
    pub fn show(&mut self, ctx: &egui::Context, account: &Account, images: &ImageStore) -> bool {
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("rank_history"))
            .frame(theme::dialog_frame())
            .show(ctx, |ui| {
                ui.set_width(DIALOG_WIDTH);
                close = self.header(ui, account, images);
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let views = [Segment::new(ChartView::Rank, "Ранг"), Segment::new(ChartView::Lp, "LP за игру")];
                    widgets::segmented(ui, "history_view", &mut self.view, &views, 30.0);
                    let queues = Queue::ALL.map(|q| Segment::new(q, q.label()));
                    widgets::segmented(ui, "history_queue", &mut self.queue, &queues, 30.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let periods = [Period::Week, Period::Month, Period::All].map(|p| Segment::new(p, p.label()));
                        widgets::segmented(ui, "history_period", &mut self.period, &periods, 30.0);
                    });
                });
                ui.add_space(12.0);

                let now = unix_now();
                let since = now - self.period.days() * DAY;
                let history = &account.history;
                let current = account.cache.as_ref().and_then(|c| self.queue.stats(&c.ranked));
                match self.view {
                    ChartView::Rank => stat_tiles(ui, history, self.queue, since, current),
                    ChartView::Lp => lp_tiles(ui, history, self.queue, since),
                }
                ui.add_space(12.0);
                // Окно приложения может быть низким: график и список делят то, что осталось
                // после заголовка, переключателей и плиток (~300 px).
                let room = (ctx.content_rect().height() - 300.0).max(180.0);
                let chart_height = (room * 0.6).clamp(120.0, 230.0);
                let list_height = (room - chart_height - 40.0).clamp(60.0, 170.0);
                match self.view {
                    ChartView::Rank => chart(ui, history, self.queue, since, now, vec2(DIALOG_WIDTH, chart_height), true),
                    ChartView::Lp => {
                        let games = account.cache.as_ref().and_then(|c| c.matches.as_deref()).unwrap_or(&[]);
                        lp_chart(ui, history, games, self.queue, since, vec2(DIALOG_WIDTH, chart_height));
                    }
                }
                ui.add_space(14.0);
                changes_list(ui, history, self.queue, since, list_height);
            });
        close || modal.should_close()
    }

    /// Эмблема, «История ранга», Riot ID и текущий ранг. Возвращает true — «закрыть».
    fn header(&self, ui: &mut egui::Ui, account: &Account, images: &ImageStore) -> bool {
        let mut close = false;
        let current = account.cache.as_ref().map(|c| self.queue.stats(&c.ranked));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            let tier = current.flatten().map(|s| s.tier);
            account_card::emblem(ui, images, tier, current.is_some(), 46.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(RichText::new("История ранга").size(16.0).semibold().color(theme::TEXT));
                    widgets::tag(ui, &account.riot_id.to_string(), Tone::Neutral);
                });
                let text = match current {
                    Some(Some(s)) => format!("{} · {} · {} LP", self.queue.label(), s.rank_label(), s.lp),
                    Some(None) => format!("{} · без ранга", self.queue.label()),
                    None => format!("{} · нет данных", self.queue.label()),
                };
                ui.label(RichText::new(text).size(12.0).color(theme::TEXT_MUTED));
            });
            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                close = ui.add(IconButton::new(Icon::Close)).on_hover_text("Закрыть (Esc)").clicked();
            });
        });
        close
    }
}

/// Четыре плитки: изменение LP, игры, пик и текущий ранг.
fn stat_tiles(ui: &mut egui::Ui, history: &[RankPoint], queue: Queue, since: i64, current: Option<&RankedStats>) {
    let progress = history::progress_since(history, queue, since);
    // Пик: самая высокая точка за период (вместе с рангом на его начало).
    let peak = history
        .iter()
        .filter(|p| p.queue == queue)
        .filter(|p| p.taken_at >= since)
        .chain(history.iter().rev().find(|p| p.queue == queue && p.taken_at < since))
        .max_by_key(|p| history::ladder(&p.stats));

    let tiles: [(&str, String, Color32, String); 4] = [
        match &progress {
            Some(p) => ("Изменение", history::signed_lp(p.lp), lp_color(p.lp), "за период".into()),
            None => ("Изменение", "±0 LP".into(), theme::TEXT_MUTED, "без изменений".into()),
        },
        match &progress {
            Some(p) => match p.games() {
                Some(games) => ("Игры", games.to_string(), theme::TEXT, p.record()),
                None => ("Игры", format!("{}W", p.wins), theme::TEXT, "поражения скрыты".into()),
            },
            None => ("Игры", "0".into(), theme::TEXT_MUTED, "за период".into()),
        },
        match peak {
            Some(p) => (
                "Пик",
                p.stats.rank_label(),
                theme::tier_color(Some(p.stats.tier)),
                format!("{} LP", p.stats.lp),
            ),
            None => ("Пик", "—".into(), theme::TEXT_MUTED, "нет данных".into()),
        },
        match current {
            Some(s) => (
                "Сейчас",
                s.rank_label(),
                theme::tier_color(Some(s.tier)),
                match (s.winrate(), s.games()) {
                    (Some(wr), Some(games)) => format!("{} LP · {wr:.0}% из {games}", s.lp),
                    _ => format!("{} LP · {} побед", s.lp, s.wins),
                },
            ),
            None => ("Сейчас", "Без ранга".into(), theme::TEXT_MUTED, String::new()),
        },
    ];
    tile_row(ui, tiles);
}

/// Из чего сложилось одно изменение LP — для подсказки столбика.
fn step_text(progress: &Progress) -> String {
    match (progress.step_games(), progress.games()) {
        (StepGames::Win, _) => "победа".to_string(),
        (StepGames::Loss, _) => "поражение".to_string(),
        // LP меняются и без игры: их снимают за выход из выбора чемпионов и за простой.
        (StepGames::Several, Some(0)) if progress.lp < 0 => {
            "без игр: выход из выбора чемпионов или сгорание ранга".to_string()
        }
        (StepGames::Several, Some(0)) => "без игр".to_string(),
        (StepGames::Several, None) if progress.wins == 0 => "поражения скрыты".to_string(),
        (StepGames::Several, _) => format!("{} подряд", progress.record()),
    }
}

/// Четыре плитки для «LP за игру»: в среднем за победу и за поражение, итог, перекос.
fn lp_tiles(ui: &mut egui::Ui, history: &[RankPoint], queue: Queue, since: i64) {
    let steps: Vec<Progress> = history::steps(history, queue)
        .into_iter()
        .filter(|(_, point)| point.taken_at >= since)
        .map(|(previous, point)| Progress::between(&previous.stats, &point.stats))
        .collect();
    let (win, loss) = history::lp_averages(&steps);
    let average = |title, value: Option<(i32, u32)>| match value {
        Some((lp, games)) => (title, history::signed_lp(lp), lp_color(lp), format!("в среднем, {}", crate::lobby::games_count(games))),
        None => (title, "—".to_string(), theme::TEXT_MUTED, "нет отдельных игр".to_string()),
    };
    let progress = history::progress_since(history, queue, since);
    let tiles: [(&str, String, Color32, String); 4] = [
        average("За победу", win),
        average("За поражение", loss),
        match &progress {
            Some(p) => ("Итог", history::signed_lp(p.lp), lp_color(p.lp), format!("{} за период", p.record())),
            None => ("Итог", "±0 LP".into(), theme::TEXT_MUTED, "без изменений".into()),
        },
        // Перекос: за победу дают больше, чем снимают за поражение, — обычно MMR выше ранга.
        match (win, loss) {
            (Some((win, _)), Some((loss, _))) => {
                let skew = win + loss;
                let sub = match skew {
                    0 => "поровну",
                    1.. => "MMR, похоже, выше ранга",
                    _ => "MMR, похоже, ниже ранга",
                };
                ("Перекос", history::signed_lp(skew), lp_color(skew), sub.into())
            }
            _ => ("Перекос", "—".into(), theme::TEXT_MUTED, "мало игр".into()),
        },
    ];
    tile_row(ui, tiles);
}

/// Ряд из четырёх плиток «заголовок / значение / подпись».
fn tile_row(ui: &mut egui::Ui, tiles: [(&str, String, Color32, String); 4]) {
    const GAP: f32 = 10.0;
    let width = (DIALOG_WIDTH - GAP * 3.0) / 4.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        for (title, value, color, sub) in tiles {
            egui::Frame::new()
                .fill(white(5))
                .stroke(Stroke::new(1.0, white(14)))
                .corner_radius(theme::RADIUS)
                .inner_margin(Margin::symmetric(12, 9))
                .show(ui, |ui| {
                    // Внутри `horizontal` рамка тоже раскладывает в строку — нужен столбец.
                    ui.vertical(|ui| {
                        ui.set_width(width - 24.0);
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(theme::caps(title));
                        ui.add(egui::Label::new(RichText::new(value).size(16.0).semibold().color(color)).truncate());
                        ui.add(egui::Label::new(RichText::new(sub).size(10.5).color(theme::TEXT_MUTED)).truncate());
                    });
                });
        }
    });
}

/// Список изменений за период, новые сверху; не выше `max_height`, дальше прокрутка.
fn changes_list(ui: &mut egui::Ui, history: &[RankPoint], queue: Queue, since: i64, max_height: f32) {
    let steps: Vec<_> = history::steps(history, queue)
        .into_iter()
        .filter(|(_, point)| point.taken_at >= since)
        .collect();
    ui.label(theme::caps(&format!("Изменения · {}", steps.len())));
    ui.add_space(4.0);
    if steps.is_empty() {
        let mut newest = history.iter().rev().filter(|p| p.queue == queue);
        let text = match (newest.next(), newest.next()) {
            (None, _) => {
                "История пока пуста. Приложение запоминает ранг при каждом обновлении — \
                 после следующих игр здесь появятся изменения и график."
            }
            // Свежая запись есть, а изменения нет: предыдущая — из прошлого сезона.
            (Some(last), Some(_)) if last.taken_at >= since => {
                "Начался новый сезон. Изменения появятся после следующих игр."
            }
            _ => "За этот период ранг не менялся.",
        };
        ui.add(egui::Label::new(RichText::new(text).size(12.0).color(theme::TEXT_MUTED)).wrap());
        return;
    }
    // Высота задана явно, как в окне игры: иначе в модальном окне область прокрутки
    // берёт место, оставшееся с прошлого кадра, и сжимается до пары строк.
    let height = max_height.min(steps.len() as f32 * 30.0);
    egui::ScrollArea::vertical()
        .max_height(height)
        .min_scrolled_height(height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (previous, point) in steps {
                change_row(ui, previous, point);
            }
        });
}

/// «3 ч назад · Золото II · 54 LP · Повышение · +19 LP · 1W».
fn change_row(ui: &mut egui::Ui, previous: &RankPoint, point: &RankPoint) {
    let delta = Progress::between(&previous.stats, &point.stats);
    let stats = &point.stats;
    ui.allocate_ui_with_layout(vec2(ui.available_width(), 26.0), Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.allocate_ui_with_layout(vec2(96.0, 20.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_width(96.0);
            ui.label(RichText::new(format::relative_time(point.taken_at)).size(11.5).color(theme::TEXT_MUTED));
        });
        ui.label(
            RichText::new(stats.rank_label())
                .size(12.5)
                .semibold()
                .color(theme::tier_color(Some(stats.tier))),
        );
        ui.label(RichText::new(format!("{} LP", stats.lp)).size(12.0).color(theme::TEXT));
        let change = history::RankChange {
            queue: point.queue,
            before: Some(previous.stats.clone()),
            after: stats.clone(),
        };
        match change.promotion() {
            Some(true) => {
                widgets::tag(ui, "Повышение", Tone::Green);
            }
            Some(false) => {
                widgets::tag(ui, "Понижение", Tone::Red);
            }
            None => {}
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(delta.record()).size(11.5).color(theme::TEXT_MUTED));
            ui.label(
                RichText::new(history::signed_lp(delta.lp))
                    .size(12.5)
                    .semibold()
                    .color(lp_color(delta.lp)),
            );
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riot::{Division, Tier};

    /// Надписи одного кадра и цвета кружков на графике — по порядку.
    fn painted(mut draw: impl FnMut(&mut egui::Ui)) -> (Vec<String>, Vec<Color32>) {
        fn collect(shape: &egui::Shape, texts: &mut Vec<String>, dots: &mut Vec<Color32>) {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.text().to_string()),
                egui::Shape::Circle(circle) if circle.stroke.width > 0.0 => dots.push(circle.stroke.color),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, texts, dots)),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| draw(ui));
        let (mut texts, mut dots) = (Vec::new(), Vec::new());
        output.shapes.iter().for_each(|clipped| collect(&clipped.shape, &mut texts, &mut dots));
        output.drop_without_applying_deltas();
        (texts, dots)
    }

    /// Сброс сезона — не проигранная игра: точка на графике не красная, а список говорит о
    /// новом сезоне, а не «ранг не менялся».
    #[test]
    fn season_reset_is_not_shown_as_a_loss() {
        let now = unix_now();
        let point = |at: i64, tier, lp, wins, losses| RankPoint {
            queue: Queue::Solo,
            taken_at: now - at,
            stats: RankedStats {
                tier,
                division: Division::Four,
                lp,
                wins,
                losses: Some(losses),
            },
        };
        let mut history = vec![
            point(20 * DAY, Tier::Platinum, 35, 244, 239),
            point(2 * DAY, Tier::Iron, 40, 1, 0),
        ];
        let show = |history: &[RankPoint]| {
            painted(|ui| {
                chart(ui, history, Queue::Solo, now - 7 * DAY, now, vec2(DIALOG_WIDTH, 200.0), true);
                changes_list(ui, history, Queue::Solo, now - 7 * DAY, 100.0);
            })
        };
        let (texts, dots) = show(&history);
        assert_eq!(dots, [theme::ACCENT_LIGHT, theme::ACCENT_LIGHT]);
        assert!(texts.iter().any(|text| text.starts_with("Начался новый сезон")), "{texts:?}");

        // Следующее поражение — обычное: красная точка и строка в списке.
        history.push(point(DAY, Tier::Iron, 20, 1, 1));
        let (texts, dots) = show(&history);
        assert_eq!(dots, [theme::ACCENT_LIGHT, theme::ACCENT_LIGHT, theme::RED]);
        assert!(texts.iter().any(|text| text == "−20 LP"), "{texts:?}");
    }

    /// Выход из выбора чемпионов снимает LP без игры — это не «0W 0L подряд».
    #[test]
    fn change_without_games_is_not_a_streak() {
        let text = |lp, wins, losses| step_text(&Progress { lp, wins, losses });
        assert_eq!(text(-5, 0, Some(0)), "без игр: выход из выбора чемпионов или сгорание ранга");
        assert_eq!(text(12, 0, Some(0)), "без игр");
        assert_eq!(text(-30, 0, None), "поражения скрыты");
        assert_eq!(text(21, 1, Some(0)), "победа");
        assert_eq!(text(-18, 0, Some(1)), "поражение");
        assert_eq!(text(24, 3, Some(2)), "3W 2L подряд");
    }

    /// График «LP за игру» рисуется без паники: пустой, с одной игрой и с повышением.
    #[test]
    fn lp_chart_draws() {
        let now = unix_now();
        let point = |at: i64, division, lp, wins, losses| RankPoint {
            queue: Queue::Solo,
            taken_at: now - at,
            stats: RankedStats {
                tier: Tier::Gold,
                division,
                lp,
                wins,
                losses: Some(losses),
            },
        };
        let history = vec![
            point(5 * DAY, Division::Three, 80, 10, 10),
            point(4 * DAY, Division::Two, 1, 11, 10),
            point(3 * DAY, Division::Two, 0, 11, 11),
            point(2 * DAY, Division::Two, 40, 13, 11),
        ];
        assert_eq!(history::steps(&history, Queue::Solo).len(), 3);
        let ctx = egui::Context::default();
        for history in [&history[..], &history[..0]] {
            ctx.run_ui(egui::RawInput::default(), |ui| {
                lp_tiles(ui, history, Queue::Solo, now - 30 * DAY);
                lp_chart(ui, history, &[], Queue::Solo, now - 30 * DAY, vec2(DIALOG_WIDTH, 200.0));
                // График ранга: весь период, период с одной записью и без записей.
                for since in [now - 30 * DAY, now - 2 * DAY - 1, now - DAY] {
                    chart(ui, history, Queue::Solo, since, now, vec2(DIALOG_WIDTH, 200.0), true);
                }
            })
            .drop_without_applying_deltas();
        }
    }
}
