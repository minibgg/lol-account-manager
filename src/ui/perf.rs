//! Производительность: сколько кадров в секунду рисовать, что делать в неактивном окне
//! и нужны ли плавные переходы. Панель на экране настроек.
//!
//! Без анимаций окно и так рисует кадр, только когда что-то случилось (нажатие, событие
//! клиента). Постоянно рисуют только анимации: снег с гирляндой и карточка после игры.
//! Вместо `ctx.request_repaint()` они зовут [`animate`]: так частота кадров одна на всё.
//!
//! Частота задаётся двумя способами:
//! - «как у монитора» — вертикальная синхронизация, кадр в такт экрану;
//! - число — синхронизация выключена, следующий кадр заказываем сами через
//!   `request_repaint_after`. Так работает и 240 на мониторе 60 Гц.

use std::time::{Duration, Instant};

use eframe::egui::{self, Id, Rect, RichText, Sense, Stroke, StrokeKind, Ui, vec2};

use super::theme;
use super::widgets::{self, Segment};

/// Частота кадров в активном окне.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rate {
    /// В такт монитору (вертикальная синхронизация).
    Monitor,
    /// Ровно столько кадров в секунду, без синхронизации.
    Fps(u16),
    /// Сколько успеет видеокарта.
    Unlimited,
}

impl Rate {
    pub const ALL: [Self; 6] = [Self::Monitor, Self::Fps(60), Self::Fps(120), Self::Fps(144), Self::Fps(240), Self::Unlimited];

    fn label(self) -> String {
        match self {
            Self::Monitor => "как у монитора".into(),
            Self::Fps(n) => n.to_string(),
            Self::Unlimited => "без ограничения".into(),
        }
    }

    fn key(self) -> String {
        match self {
            Self::Monitor => "monitor".into(),
            Self::Fps(n) => n.to_string(),
            Self::Unlimited => "max".into(),
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        match key {
            "monitor" => Some(Self::Monitor),
            "max" => Some(Self::Unlimited),
            n => n.parse().ok().filter(|n| (10..=1000).contains(n)).map(Self::Fps),
        }
    }
}

/// Что делать с анимациями, когда окно не в фокусе (под игрой, за браузером).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Away {
    /// Как в активном окне.
    Same,
    /// Не чаще стольких кадров в секунду.
    Fps(u16),
    /// Анимации стоят до возвращения в окно.
    Stop,
}

impl Away {
    pub const ALL: [Self; 4] = [Self::Same, Self::Fps(30), Self::Fps(10), Self::Stop];

    fn label(self) -> String {
        match self {
            Self::Same => "как обычно".into(),
            Self::Fps(n) => format!("{n} кадров/с"),
            Self::Stop => "остановить анимации".into(),
        }
    }

    fn key(self) -> String {
        match self {
            Self::Same => "same".into(),
            Self::Fps(n) => n.to_string(),
            Self::Stop => "stop".into(),
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        match key {
            "same" => Some(Self::Same),
            "stop" => Some(Self::Stop),
            n => n.parse().ok().filter(|n| (1..=1000).contains(n)).map(Self::Fps),
        }
    }
}

/// Готовый набор настроек — карточки сверху панели.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preset {
    Eco,
    Monitor,
    Max,
    /// Набор не совпадает ни с одним готовым.
    Custom,
}

impl Preset {
    const ALL: [Self; 4] = [Self::Eco, Self::Monitor, Self::Max, Self::Custom];

    fn title(self) -> &'static str {
        match self {
            Self::Eco => "Экономно",
            Self::Monitor => "Как у монитора",
            Self::Max => "Максимум",
            Self::Custom => "Свои",
        }
    }

    fn about(self) -> &'static str {
        match self {
            Self::Eco => "60 кадров/с; в неактивном окне анимации стоят; без плавных переходов",
            Self::Monitor => "кадр в такт экрану; в неактивном окне — 30 кадров/с",
            Self::Max => "240 кадров/с всегда, в том числе в неактивном окне",
            Self::Custom => "каждый пункт отдельно — в «подробнее»",
        }
    }

    fn settings(self) -> Option<Perf> {
        let (rate, away, transitions) = match self {
            Self::Eco => (Rate::Fps(60), Away::Stop, false),
            Self::Monitor => (Rate::Monitor, Away::Fps(30), true),
            Self::Max => (Rate::Fps(240), Away::Same, true),
            Self::Custom => return None,
        };
        Some(Perf { rate, away, transitions })
    }
}

/// Настройки производительности. По умолчанию — «Как у монитора».
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Perf {
    pub rate: Rate,
    pub away: Away,
    /// Плавные переходы egui: раскрытие блоков, подсветка кнопок.
    pub transitions: bool,
}

impl Default for Perf {
    fn default() -> Self {
        Self {
            rate: Rate::Monitor,
            away: Away::Fps(30),
            transitions: true,
        }
    }
}

/// Как часто рисовать кадры, пока идёт анимация.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    /// Каждый кадр, сколько позволит синхронизация (или видеокарта без неё).
    EveryFrame,
    /// Через такой промежуток после начала кадра.
    Every(Duration),
    /// Анимации стоят.
    Stopped,
}

impl Perf {
    /// Для window.ron: «monitor|30|1».
    pub fn key(&self) -> String {
        format!("{}|{}|{}", self.rate.key(), self.away.key(), u8::from(self.transitions))
    }

    /// Обратно из строки; непонятное значение — настройки по умолчанию.
    pub fn from_key(key: &str) -> Self {
        Self::parse(key).unwrap_or_default()
    }

    fn parse(key: &str) -> Option<Self> {
        let mut parts = key.split('|');
        Some(Self {
            rate: Rate::from_key(parts.next()?)?,
            away: Away::from_key(parts.next()?)?,
            transitions: parts.next()? == "1",
        })
    }

    pub fn preset(&self) -> Preset {
        Preset::ALL.into_iter().find(|p| p.settings() == Some(*self)).unwrap_or(Preset::Custom)
    }

    /// Нужна ли вертикальная синхронизация.
    pub fn vsync(&self) -> bool {
        self.rate == Rate::Monitor
    }

    /// Темп анимаций: в активном окне — по частоте кадров, в неактивном — по `away`,
    /// а в спрятанном в трей (`hidden`) они стоят всегда: их никто не видит.
    pub fn pace(&self, focused: bool, hidden: bool) -> Pace {
        if hidden {
            return Pace::Stopped;
        }
        let active = match self.rate {
            Rate::Monitor | Rate::Unlimited => Pace::EveryFrame,
            Rate::Fps(n) => Pace::Every(interval(n)),
        };
        if focused {
            return active;
        }
        match (self.away, active) {
            (Away::Same, _) => active,
            (Away::Stop, _) => Pace::Stopped,
            // Не чаще, чем в активном окне: 30 в неактивном при 20 в активном — это 20.
            (Away::Fps(n), Pace::Every(d)) => Pace::Every(d.max(interval(n))),
            (Away::Fps(n), _) => Pace::Every(interval(n)),
        }
    }
}

/// Длительность плавных переходов egui по умолчанию (`Style::animation_time`).
const ANIMATION_TIME: f32 = 0.2;

fn interval(fps: u16) -> Duration {
    Duration::from_secs_f64(1.0 / f64::from(fps.max(1)))
}

/// Темп текущего кадра и когда он начался — их кладёт [`begin_frame`], читает [`animate`].
#[derive(Clone, Copy)]
struct FramePace {
    pace: Pace,
    started: Instant,
}

fn pace_id() -> Id {
    Id::unique("perf_pace")
}

/// В начале кадра: запомнить темп для [`animate`], включить или выключить
/// синхронизацию и плавные переходы.
pub fn begin_frame(ctx: &egui::Context, frame: &mut eframe::Frame, perf: &Perf, focused: bool, hidden: bool) {
    let current = FramePace {
        pace: perf.pace(focused, hidden),
        started: Instant::now(),
    };
    ctx.data_mut(|d| d.insert_temp(pace_id(), current));
    if let Some(mut surface) = frame.wgpu_surface_config() {
        use eframe::wgpu::PresentMode;
        let mode = if perf.vsync() { PresentMode::AutoVsync } else { PresentMode::AutoNoVsync };
        if surface.present_mode != mode {
            surface.present_mode = mode;
            frame.set_wgpu_surface_config(surface);
        }
    }
    let time = if perf.transitions { ANIMATION_TIME } else { 0.0 };
    if ctx.style_of(egui::Theme::Dark).animation_time != time {
        ctx.all_styles_mut(|s| s.animation_time = time);
    }
}

/// Темп анимаций в этом кадре (до первого [`begin_frame`] — каждый кадр).
pub fn pace(ctx: &egui::Context) -> Pace {
    ctx.data(|d| d.get_temp::<FramePace>(pace_id())).map_or(Pace::EveryFrame, |f| f.pace)
}

/// Анимация идёт — заказать следующий кадр по выбранной частоте.
/// Возвращает false, если анимации сейчас стоят (окно в трее или неактивно, «остановить»):
/// тогда кадр не заказан, и вызывающий решает сам, когда проснуться.
pub fn animate(ctx: &egui::Context) -> bool {
    let Some(current) = ctx.data(|d| d.get_temp::<FramePace>(pace_id())) else {
        ctx.request_repaint();
        return true;
    };
    match current.pace {
        Pace::EveryFrame => ctx.request_repaint(),
        // От начала кадра, а не от «сейчас»: иначе время на сам кадр съедает частоту.
        Pace::Every(d) => ctx.request_repaint_after((current.started + d).saturating_duration_since(Instant::now())),
        Pace::Stopped => return false,
    }
    true
}

/// Счётчик кадров за последнюю секунду — для строки «сейчас: N кадров/с».
#[derive(Debug)]
pub struct FpsMeter {
    since: Instant,
    frames: u32,
    last: u32,
}

impl Default for FpsMeter {
    fn default() -> Self {
        Self {
            since: Instant::now(),
            frames: 0,
            last: 0,
        }
    }
}

impl FpsMeter {
    pub fn tick(&mut self) {
        self.frames += 1;
        let elapsed = self.since.elapsed();
        if elapsed >= Duration::from_secs(1) {
            self.last = (f64::from(self.frames) / elapsed.as_secs_f64()).round() as u32;
            self.frames = 0;
            self.since = Instant::now();
        }
    }

    pub fn fps(&self) -> u32 {
        self.last
    }
}

/// Панель «Производительность». `details` — раскрыты ли отдельные пункты.
/// Возвращает true, если настройки изменились.
pub fn settings(ui: &mut Ui, perf: &mut Perf, details: &mut bool, meter: &FpsMeter, focused: bool) -> bool {
    let before = *perf;
    ui.label(theme::caps("Производительность"));
    ui.add_space(8.0);
    preset_cards(ui, perf, details);
    ui.add_space(8.0);

    let arrow = if *details { "▾" } else { "▸" };
    let link = RichText::new(format!("{arrow} подробнее: частота кадров, неактивное окно, переходы"))
        .size(12.0)
        .color(theme::TEXT_HINT);
    if ui.add(egui::Label::new(link).sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
        *details = !*details;
    }
    if *details {
        ui.add_space(8.0);
        let label = |text: &str| RichText::new(text).size(12.5).color(theme::TEXT);
        let note = |ui: &mut Ui, text: &str| {
            ui.add(egui::Label::new(RichText::new(text).size(12.0).color(theme::TEXT_MUTED)).wrap());
        };
        ui.label(label("частота кадров"));
        ui.add_space(4.0);
        let rates = Rate::ALL.map(|r| Segment::new(r, r.label()));
        widgets::segmented(ui, "perf_rate", &mut perf.rate, &rates, 28.0);
        ui.add_space(4.0);
        note(
            ui,
            "«Как у монитора» — кадр в такт экрану, без разрывов картинки. Число — ровно столько \
             кадров в секунду, даже если монитор быстрее или медленнее.",
        );
        ui.add_space(10.0);
        ui.label(label("когда окно не активно"));
        ui.add_space(4.0);
        let aways = Away::ALL.map(|a| Segment::new(a, a.label()));
        widgets::segmented(ui, "perf_away", &mut perf.away, &aways, 28.0);
        ui.add_space(4.0);
        note(
            ui,
            "Окно не в фокусе: под игрой, за браузером. Свёрнутое или спрятанное в трей окно \
             и так ничего не рисует.",
        );
        ui.add_space(10.0);
        ui.checkbox(&mut perf.transitions, label("плавные переходы: раскрытие блоков, подсветка кнопок"));
    }

    ui.add_space(10.0);
    let state = if focused { "окно активно" } else { "окно не активно" };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let mono = |text: String, color| RichText::new(text).font(theme::mono(11.5)).color(color);
        ui.label(mono("сейчас: ".into(), theme::TEXT_HINT));
        ui.label(mono(format!("{} кадров/с", meter.fps()), theme::GREEN_TEXT));
        ui.label(mono(format!(" · {state}"), theme::TEXT_HINT));
    });
    ui.add(
        egui::Label::new(
            RichText::new("Когда ничего не движется, кадр рисуется только по нажатию или событию — тогда здесь мало.")
                .size(11.5)
                .color(theme::TEXT_HINT),
        )
        .wrap(),
    );
    // Обновлять счётчик, даже если в окне ничего не происходит.
    ui.ctx().request_repaint_after(Duration::from_secs(1));
    *perf != before
}

/// Четыре карточки наборов в ряд. «Свои» раскрывает подробности, не меняя значений.
fn preset_cards(ui: &mut Ui, perf: &mut Perf, details: &mut bool) {
    const GAP: f32 = 10.0;
    const PAD: f32 = 10.0;
    let current = perf.preset();
    let width = ((ui.available_width() - GAP * 3.0) / 4.0).max(80.0);
    // Высота — по самому длинному описанию.
    let galleys: Vec<_> = Preset::ALL
        .iter()
        .map(|p| {
            let selected = *p == current;
            let title_color = if selected { theme::ACCENT_TEXT } else { theme::TEXT };
            let title = ui.painter().layout(p.title().into(), egui::FontId::proportional(13.0), title_color, width - PAD * 2.0);
            let about = ui.painter().layout(p.about().into(), egui::FontId::proportional(11.5), theme::TEXT_MUTED, width - PAD * 2.0);
            (title, about)
        })
        .collect();
    let height = galleys.iter().map(|(t, a)| t.size().y + 4.0 + a.size().y).fold(0.0, f32::max) + PAD * 2.0;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        for (preset, (title, about)) in Preset::ALL.into_iter().zip(galleys) {
            let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
            let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
            if response.clicked() {
                match preset.settings() {
                    Some(settings) => *perf = settings,
                    None => *details = true,
                }
            }
            let selected = preset == current;
            let painter = ui.painter();
            let (fill, stroke) = if selected {
                (theme::alpha(theme::ACCENT, 20), theme::ACCENT)
            } else if response.hovered() {
                (theme::alpha(theme::TEXT, 6), theme::TEXT_HINT)
            } else {
                (egui::Color32::TRANSPARENT, theme::BORDER)
            };
            painter.rect(rect, theme::RADIUS, fill, Stroke::new(1.0, stroke), StrokeKind::Inside);
            let inner = Rect::from_min_max(rect.min + vec2(PAD, PAD), rect.max - vec2(PAD, PAD));
            let title_h = title.size().y;
            painter.galley(inner.min, title, theme::TEXT);
            painter.galley(inner.min + vec2(0.0, title_h + 4.0), about, theme::TEXT_MUTED);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_round_trip_and_presets() {
        for preset in [Preset::Eco, Preset::Monitor, Preset::Max] {
            let perf = preset.settings().unwrap();
            assert_eq!(Perf::from_key(&perf.key()), perf);
            assert_eq!(perf.preset(), preset);
        }
        let custom = Perf {
            rate: Rate::Unlimited,
            away: Away::Fps(10),
            transitions: true,
        };
        assert_eq!(Perf::from_key(&custom.key()), custom);
        assert_eq!(custom.preset(), Preset::Custom);
        assert_eq!(Perf::from_key("мусор"), Perf::default());
        assert_eq!(Perf::default().preset(), Preset::Monitor);
    }

    #[test]
    fn pace_follows_focus() {
        let eco = Preset::Eco.settings().unwrap();
        assert_eq!(eco.pace(true, false), Pace::Every(interval(60)));
        assert_eq!(eco.pace(false, false), Pace::Stopped);
        let monitor = Perf::default();
        assert_eq!(monitor.pace(true, false), Pace::EveryFrame);
        assert_eq!(monitor.pace(false, false), Pace::Every(interval(30)));
        let slow = Perf {
            rate: Rate::Fps(20),
            away: Away::Fps(30),
            transitions: true,
        };
        assert_eq!(slow.pace(false, false), Pace::Every(interval(20)));
        assert!(!Preset::Max.settings().unwrap().vsync());
        assert!(monitor.vsync());
    }

    /// Окно в трее не видно: анимации стоят при любых настройках — даже «240 всегда».
    #[test]
    fn nothing_moves_in_the_tray() {
        for preset in [Preset::Eco, Preset::Monitor, Preset::Max] {
            let perf = preset.settings().unwrap();
            assert_eq!(perf.pace(false, true), Pace::Stopped, "{preset:?}");
            // Окно только что спрятали, а система ещё считает его активным.
            assert_eq!(perf.pace(true, true), Pace::Stopped, "{preset:?}");
        }
    }

    #[test]
    fn panel_draws() {
        let ctx = egui::Context::default();
        let mut perf = Perf::default();
        let mut details = true;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            settings(ui, &mut perf, &mut details, &FpsMeter::default(), true);
        })
        .drop_without_applying_deltas();
        assert_eq!(perf, Perf::default());
    }
}
