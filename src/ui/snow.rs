//! Зимнее оформление (декабрь–февраль): снег из символов, сугробы, гирлянда,
//! снег на панели аккаунта, снежки и снеговик. Идея и физика — из фона op.gg v2
//! (AsciiBackground): снег трёх глубин, сугробы из `@ 8 o`, гирлянда `~ +` с лампочками.
//!
//! Всё рисуется символами моноширинного шрифта на сетке 8×11 px: снежинки — где угодно,
//! сугробы и гирлянда — по сетке. Пока что-то открыто на весь экран (игра, видео),
//! окно свёрнуто или в трее, снег стоит и не тратит процессор; в неактивном окне идёт
//! с частотой 30 кадров.
//!
//! Окно (app.rs) каждый кадр:
//! 1. [`Snow::begin`] сразу после фона — физика и «задний» слой (под текстом);
//! 2. сообщает, где гирлянда, сугробы и панель аккаунта ([`Snow::garland_area`] и т. п.);
//! 3. [`Snow::end`] в самом конце — щелчки и «передний» слой (снег на панели, снеговик,
//!    снежок, комья — поверх текста).

use std::f32::consts::PI;

use eframe::egui::{self, Align2, Color32, FontId, Id, Painter, Pos2, Rect, Sense, Ui, pos2};
use eframe::epaint::TextShape;

use crate::riot::Tier;

/// Сетка символов: ширина и высота клетки.
const CW: f32 = 8.0;
const CH: f32 = 11.0;
/// Высота полосы сугробов внизу окна, в строках.
pub const DRIFT_ROWS: f32 = 6.0;
/// Высота полосы гирлянды под шапкой.
pub const GARLAND_HEIGHT: f32 = 34.0;
/// Отступ над панелью аккаунта, где копится снег.
pub const CAP_GAP: f32 = 30.0;

const GROWTH: f32 = 2.7;
const MELT_FACTOR: f32 = 0.99994;
const MELT_STEP: f32 = 0.00008;
/// Скорость всего (1 — как в op.gg v2).
const SPEED: f32 = 1.4;
/// Скорости подобраны в макете на мониторе 240 Гц, где шаг анимации — один кадр.
/// Здесь они от частоты кадров не зависят: шаг = время кадра × 240.
const MOCKUP_FPS: f32 = 240.0;
const SPAN: f32 = 70.0;
const SAG: f32 = 8.0;
/// Доля снежинок, которые задерживаются на панели аккаунта (остальные пролетают вниз).
const CAP_CATCH: f32 = 0.15;
/// Цвет снега «белый».
const WHITE: [u8; 3] = [0xF5, 0xFA, 0xFF];
const WIRE: Color32 = Color32::from_rgba_premultiplied(75, 80, 88, 128);
const HAT: Color32 = Color32::from_rgb(150, 160, 175);
const CARROT: Color32 = Color32::from_rgb(242, 166, 90);

/// Ранги по порядку, их названия и цвета (палитра `RankColor` из op.gg v2).
pub const TIERS: [(Tier, &str, &str, [u8; 3]); 10] = [
    (Tier::Iron, "iron", "железо", [0x82, 0x83, 0x88]),
    (Tier::Bronze, "bronze", "бронза", [0xA9, 0x71, 0x48]),
    (Tier::Silver, "silver", "серебро", [0xB4, 0xC1, 0xC9]),
    (Tier::Gold, "gold", "золото", [0xF1, 0xA8, 0x0A]),
    (Tier::Platinum, "platinum", "платина", [0x3F, 0xA5, 0xBF]),
    (Tier::Emerald, "emerald", "изумруд", [0x10, 0xB9, 0x81]),
    (Tier::Diamond, "diamond", "алмаз", [0x4A, 0xA8, 0xF8]),
    (Tier::Master, "master", "мастер", [0xC0, 0x54, 0xF7]),
    (Tier::Grandmaster, "grandmaster", "грандмастер", [0xFF, 0x4D, 0x4D]),
    (Tier::Challenger, "challenger", "претендент", [0xF4, 0xC8, 0x74]),
];

/// Цвет ранга из палитры op.gg v2.
pub fn tier_rgb(tier: Tier) -> [u8; 3] {
    TIERS.iter().find(|t| t.0 == tier).map_or(WHITE, |t| t.3)
}

/// Название ранга по-русски, строчными: «золото».
pub fn tier_name(tier: Tier) -> &'static str {
    TIERS.iter().find(|t| t.0 == tier).map_or("", |t| t.2)
}

pub fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

/// Режим погоды, который выбрал пользователь.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeatherMode {
    /// Погода меняется сама.
    Auto,
    Calm,
    Snow,
    Wind,
    /// Снег и гирлянда стоят.
    Off,
}

impl WeatherMode {
    pub fn key(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Calm => "calm",
            Self::Snow => "snow",
            Self::Wind => "wind",
            Self::Off => "off",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        [Self::Auto, Self::Calm, Self::Snow, Self::Wind, Self::Off].into_iter().find(|m| m.key() == key)
    }

    fn fixed(self) -> Option<Weather> {
        match self {
            Self::Calm => Some(Weather::Calm),
            Self::Snow => Some(Weather::Snow),
            Self::Wind => Some(Weather::Wind),
            Self::Auto | Self::Off => None,
        }
    }
}

/// Погода сейчас.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weather {
    Calm,
    Snow,
    Wind,
}

impl Weather {
    pub fn label(self) -> &'static str {
        match self {
            Self::Calm => "тихий снег",
            Self::Snow => "снегопад",
            Self::Wind => "ветер",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Calm => "·",
            Self::Snow => "*",
            Self::Wind => "~",
        }
    }

    /// Густота (доля снежинок), скорость падения, ветер, частота порывов.
    fn params(self) -> (f32, f32, f32, f32) {
        match self {
            Self::Calm => (0.3, 0.6, 0.0, 0.0),
            Self::Snow => (0.65, 1.0, 0.35, 0.15),
            Self::Wind => (0.55, 1.1, 1.6, 0.6),
        }
    }
}

/// Цвет снега.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnowColor {
    White,
    /// Цвет соло-ранга аккаунта, в который выполнен вход в клиенте League.
    Client,
    Tier(Tier),
}

impl SnowColor {
    pub fn key(self) -> &'static str {
        match self {
            Self::White => "white",
            Self::Client => "client",
            Self::Tier(tier) => TIERS.iter().find(|t| t.0 == tier).map_or("white", |t| t.1),
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "white" => Some(Self::White),
            "client" => Some(Self::Client),
            _ => TIERS.iter().find(|t| t.1 == key).map(|t| Self::Tier(t.0)),
        }
    }
}

/// Открыто ли на весь экран другое приложение: игра (в том числе полноэкранный DirectX),
/// видео или презентация. Тот же признак Windows использует, чтобы не показывать уведомления.
fn fullscreen_now() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::{
            QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
        };
        // SAFETY: функция без аргументов, только читает состояние оболочки Windows.
        match unsafe { SHQueryUserNotificationState() } {
            Ok(state) => state == QUNS_BUSY || state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE,
            Err(_) => false,
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Зима ли сейчас (декабрь, январь, февраль) по unix-времени.
pub fn in_season(unix: i64) -> bool {
    let month = civil_month(unix.div_euclid(86_400));
    matches!(month, 12 | 1 | 2)
}

/// Месяц (1–12) по номеру дня от 1970-01-01 (алгоритм civil_from_days Говарда Хиннанта).
fn civil_month(days: i64) -> u32 {
    let z = days + 719_468;
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    (if mp < 10 { mp + 3 } else { mp - 9 }) as u32
}

/// Простой генератор случайных чисел (xorshift): криптография тут не нужна.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        (x >> 40) as f32 / (1u64 << 24) as f32
    }
}

#[derive(Clone, Copy, Default)]
struct Flake {
    x: f32,
    bx: f32,
    y: f32,
    vy: f32,
    depth: f32,
    amp: f32,
    freq: f32,
    phase: f32,
    size: u8,
    alpha: f32,
    kx: f32,
    ky: f32,
    parked: bool,
    catches: bool,
}

/// Брызги, искры, комья — символ, который летит и падает.
struct Particle {
    pos: Pos2,
    vx: f32,
    vy: f32,
    life: f32,
    ch: char,
    color: [u8; 3],
}

/// Снежинка из горсти, которую подбросили щелчком: падает и оседает.
struct Puff {
    pos: Pos2,
    vx: f32,
    vy: f32,
    depth: f32,
    big: bool,
    catches: bool,
    t: f32,
    phase: f32,
}

/// Порыв ветра — строка `~ ~~`, пролетающая по экрану.
struct Streak {
    x: f32,
    y: f32,
    v: f32,
    text: &'static str,
}

struct Bulb {
    x: f32,
    y: f32,
    index: usize,
    off: bool,
    dx: f32,
    color: [u8; 3],
}

struct Ball {
    pos: Pos2,
    size: f32,
    held: bool,
    vx: f32,
    vy: f32,
}

struct Snowman {
    built: f32,
    hat: bool,
    col: usize,
}

struct Hat {
    pos: Pos2,
    vx: f32,
    vy: f32,
    rot: f32,
    vr: f32,
}

/// Панель аккаунта: на её верхнем крае копится снег.
#[derive(Clone, Copy)]
struct Cap {
    x0: f32,
    x1: f32,
    top: f32,
}

const SNOWMAN: [&str; 4] = [" _===_ ", " (o>o) ", "<( : )>", "(  :  )"];

pub struct Snow {
    /// Галочка «зимнее оформление».
    pub enabled: bool,
    /// Строка подсказок со снегом внизу главного экрана.
    pub hints: bool,
    pub mode: WeatherMode,
    pub color: SnowColor,

    rng: Rng,
    /// Время анимации (стоит, пока окно не активно).
    t: f32,
    /// Секунды анимации — для смены погоды.
    clock: f64,
    area: Rect,
    heights: Vec<f32>,
    cap_h: Vec<f32>,
    cap_seed: f32,
    flakes: Vec<Flake>,
    sparks: Vec<Particle>,
    chunks: Vec<Particle>,
    puffs: Vec<Puff>,
    streaks: Vec<Streak>,
    bulbs: Vec<Bulb>,
    span: f32,
    weather: Weather,
    dir: f32,
    next_change: f64,
    density: f32,
    fall: f32,
    gust_rate: f32,
    wind: f32,
    gust: f32,
    color_now: [f32; 3],
    ball: Option<Ball>,
    snowman: Option<Snowman>,
    snowman_cooldown: f64,
    snowman_box: Option<Rect>,
    hit_snowman: bool,
    hat: Option<Hat>,

    garland: Option<Rect>,
    drift: Option<Rect>,
    cap: Option<Cap>,
    cap_seen: bool,
    panel_rect: Option<Rect>,

    down_now: bool,
    was_down: bool,
    press_pos: Option<Pos2>,
    down_at: f64,
    pointer: Option<Pos2>,
    pointer_delta: egui::Vec2,
    knock: bool,
    /// Открыто ли что-то на весь экран (последняя проверка и когда она была).
    fullscreen: bool,
    fullscreen_checked: Option<std::time::Instant>,
}

impl Default for Snow {
    fn default() -> Self {
        Self {
            enabled: true,
            hints: false,
            mode: WeatherMode::Auto,
            color: SnowColor::Client,
            rng: Rng(0x9E37_79B9_7F4A_7C15),
            t: 0.0,
            clock: 0.0,
            area: Rect::NOTHING,
            heights: Vec::new(),
            cap_h: Vec::new(),
            cap_seed: 0.0,
            flakes: Vec::new(),
            sparks: Vec::new(),
            chunks: Vec::new(),
            puffs: Vec::new(),
            streaks: Vec::new(),
            bulbs: Vec::new(),
            span: SPAN,
            weather: Weather::Snow,
            dir: 1.0,
            next_change: 15.0,
            density: 0.65,
            fall: 1.0,
            gust_rate: 0.15,
            wind: 0.35,
            gust: 0.0,
            color_now: [245.0, 250.0, 255.0],
            ball: None,
            snowman: None,
            snowman_cooldown: 0.0,
            snowman_box: None,
            hit_snowman: false,
            hat: None,
            garland: None,
            drift: None,
            cap: None,
            cap_seen: false,
            panel_rect: None,
            down_now: false,
            was_down: false,
            press_pos: None,
            down_at: 0.0,
            pointer: None,
            pointer_delta: egui::Vec2::ZERO,
            knock: false,
            fullscreen: false,
            fullscreen_checked: None,
        }
    }
}

/// Рельеф сугроба: у краёв окна выше, к середине ниже.
fn drift_cap(i: usize, cols: usize) -> f32 {
    let i = i as f32;
    let cols = cols as f32;
    let u = (i.min(cols - 1.0 - i) / (cols / 2.0)).max(0.0);
    let edge = 1.0 - 0.8 * (u * 1.8).min(1.0).powf(1.3);
    let hill = 0.925 + 0.075 * (i * 0.12 + 1.3).sin();
    DRIFT_ROWS * hill * edge.max(0.2)
}

fn hash(i: f32, seed: f32) -> f32 {
    let v = (i * 12.9898 + seed).sin() * 43_758.547;
    v - v.floor()
}

fn snow_alpha(c: [f32; 3], a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c[0] as u8, c[1] as u8, c[2] as u8, (a.clamp(0.0, 1.0) * 255.0) as u8)
}

fn color_alpha(c: [u8; 3], a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c[0], c[1], c[2], (a.clamp(0.0, 1.0) * 255.0) as u8)
}

fn font(size: f32) -> FontId {
    FontId::monospace(size)
}

// Столбцы сугробов адресуются по индексу: рядом нужны соседи и генератор случайных чисел.
#[allow(clippy::needless_range_loop)]
impl Snow {
    /// Идёт ли зимнее оформление вообще (галочка и сезон).
    pub fn visible(&self, unix: i64) -> bool {
        self.enabled && in_season(unix)
    }

    /// Погода сейчас и через сколько секунд сменится (в режиме «авто»).
    pub fn weather_now(&self) -> (Weather, f32, Option<u32>) {
        let left = (self.mode == WeatherMode::Auto).then(|| (self.next_change - self.clock).max(0.0).ceil() as u32);
        (self.weather, self.dir, left)
    }

    pub fn set_mode(&mut self, mode: WeatherMode) {
        self.mode = mode;
        if let Some(weather) = mode.fixed() {
            self.weather = weather;
        } else if mode == WeatherMode::Auto {
            self.next_change = self.clock;
        }
    }

    /// Полоса гирлянды (под шапкой). Щелчок по лампочке гасит или зажигает её.
    pub fn garland_area(&mut self, ui: &mut Ui, rect: Rect) {
        self.garland = Some(rect);
        let response = ui.interact(rect, Id::unique("snow_garland"), Sense::click_and_drag());
        self.track(&response);
    }

    /// Полоса сугробов (над подвалом).
    pub fn drift_area(&mut self, ui: &mut Ui, rect: Rect) {
        self.drift = Some(rect);
        let response = ui.interact(rect, Id::unique("snow_drift"), Sense::click_and_drag());
        self.track(&response);
    }

    /// Пустое место экрана: щелчок подбрасывает снег, зажатая кнопка лепит снежок.
    /// Вызывать ДО остальных виджетов области — тогда щелчки по ним достаются им.
    pub fn free_area(&mut self, ui: &mut Ui, rect: Rect) {
        let response = ui.interact(rect, Id::unique("snow_free"), Sense::click_and_drag());
        self.track(&response);
    }

    /// Панель аккаунта: на её верхнем крае копится снег, щелчок по ней стряхивает его.
    /// Вызывать ДО содержимого панели — кнопки на ней остаются нажимаемыми.
    /// `top` — где начнётся панель, `width` — её ширина (высота — с прошлого кадра).
    pub fn panel_area(&mut self, ui: &mut Ui, left: f32, top: f32, width: f32) {
        self.cap = Some(Cap { x0: left, x1: left + width, top });
        self.cap_seen = true;
        let rect = match self.panel_rect {
            Some(prev) => Rect::from_min_size(pos2(left, top - CAP_GAP), egui::vec2(width, prev.height() + CAP_GAP)),
            None => Rect::from_min_size(pos2(left, top - CAP_GAP), egui::vec2(width, CAP_GAP + 120.0)),
        };
        let response = ui.interact(rect, Id::unique("snow_panel"), Sense::click());
        if response.clicked() {
            self.knock = true;
        }
    }

    /// Где закончилась панель аккаунта — чтобы в следующем кадре ловить щелчки по ней всей.
    pub fn panel_bottom(&mut self, bottom: f32) {
        if let Some(cap) = self.cap {
            self.panel_rect = Some(Rect::from_min_max(pos2(cap.x0, cap.top), pos2(cap.x1, bottom.max(cap.top))));
        }
    }

    fn track(&mut self, response: &egui::Response) {
        if response.is_pointer_button_down_on() {
            self.down_now = true;
            if self.press_pos.is_none() {
                self.press_pos = response.interact_pointer_pos();
            }
        }
    }

    fn resize(&mut self, area: Rect) {
        let old = std::mem::take(&mut self.heights);
        let old_cols = old.len();
        self.area = area;
        let cols = (area.width() / CW).ceil() as usize + 1;
        self.heights = (0..cols)
            .map(|i| {
                if old_cols == 0 {
                    drift_cap(i, cols) * 0.15
                } else {
                    let j = (i * (old_cols - 1)) / (cols - 1).max(1);
                    old.get(j).copied().unwrap_or(0.0).min(drift_cap(i, cols))
                }
            })
            .collect();
        self.cap_h.resize(cols, 0.0);
        if self.cap_seed == 0.0 {
            self.cap_seed = 1.0 + self.rng.next() * 100.0;
        }
        let pool = ((area.width() * area.height() / 4200.0) as usize).clamp(120, 420);
        while self.flakes.len() < pool {
            let flake = self.make_flake(true);
            self.flakes.push(flake);
        }
        self.flakes.truncate(pool);
        self.layout_garland();
    }

    fn layout_garland(&mut self) {
        let width = self.area.width() - 16.0;
        let spans = (width / SPAN).round().max(1.0);
        self.span = width / spans;
        let old: Vec<bool> = self.bulbs.iter().map(|b| b.off).collect();
        self.bulbs.clear();
        let mut index = 0;
        for k in 0..spans as usize {
            for u in [0.25, 0.75] {
                index += 1;
                let x = 8.0 + self.span * (k as f32 + u);
                self.bulbs.push(Bulb {
                    x: (x / CW).round() * CW,
                    y: 0.0,
                    index,
                    off: old.get(index - 1).copied().unwrap_or(false),
                    dx: 0.0,
                    color: TIERS[index % TIERS.len()].3,
                });
            }
        }
    }

    fn make_flake(&mut self, initial: bool) -> Flake {
        let r = &mut self.rng;
        let depth = r.next();
        let w = self.area.width();
        let spread = (self.wind.abs() * 90.0).min(380.0);
        let x = if self.wind > 0.0 { -spread + r.next() * (w + spread) } else { r.next() * (w + spread) };
        Flake {
            x,
            bx: x,
            y: if initial { r.next() * self.area.height() } else { -10.0 - r.next() * 60.0 },
            vy: 0.25 + depth * 0.7,
            depth,
            amp: 6.0 + r.next() * 16.0,
            freq: 0.6 + r.next() * 1.2,
            phase: r.next() * PI * 2.0,
            size: if depth > 0.82 {
                3
            } else if depth > 0.45 {
                2
            } else {
                1
            },
            alpha: 0.35 + depth * 0.6,
            kx: 0.0,
            ky: 0.0,
            parked: false,
            catches: r.next() < CAP_CATCH,
        }
    }

    fn pick_next_weather(&mut self) {
        let order = [(Weather::Calm, 0.4), (Weather::Snow, 0.45), (Weather::Wind, 0.15)];
        let mut next = self.weather;
        while next == self.weather {
            let mut r = self.rng.next();
            for (w, p) in order {
                r -= p;
                if r <= 0.0 {
                    next = w;
                    break;
                }
            }
        }
        self.weather = next;
        if self.rng.next() < 0.5 {
            self.dir = -self.dir;
        }
        self.next_change = self.clock + 10.0 + f64::from(self.rng.next()) * 10.0;
    }

    /// Предел снега на панели аккаунта в столбце `i`: бугры и ложбины, к краям тоньше.
    fn cap_max(&self, i: usize) -> f32 {
        let Some(cap) = self.cap else { return 0.0 };
        let a = ((cap.x0 - self.area.left()) / CW).ceil() as i64;
        let b = ((cap.x1 - self.area.left() - CW) / CW).floor() as i64;
        let i = i as i64;
        if i < a || i > b {
            return 0.0;
        }
        let taper = (((i - a).min(b - i) + 1) as f32 / 5.0).min(1.0);
        let fi = i as f32;
        let noise = 0.5 + 0.5 * (0.6 * (fi * 0.23 + self.cap_seed).sin() + 0.4 * (fi * 0.61 + self.cap_seed * 1.7).sin());
        2.3 * taper * (0.3 + 0.7 * noise)
    }

    fn land(&mut self, x: f32, amount: f32) {
        let cols = self.heights.len();
        let c = ((x - self.area.left()) / CW).round() as i64;
        for k in -2..=2_i64 {
            let i = c + k;
            if i < 0 || i as usize >= cols {
                continue;
            }
            let i = i as usize;
            let add = amount * if k == 0 { 1.0 } else { 0.25 } * GROWTH * 0.3;
            self.heights[i] = (self.heights[i] + add).min(drift_cap(i, cols));
        }
    }

    fn land_cap(&mut self, x: f32, amount: f32) {
        let c = ((x - self.area.left()) / CW).round() as i64;
        for k in -1..=1_i64 {
            let i = c + k;
            if i < 0 || i as usize >= self.cap_h.len() {
                continue;
            }
            let i = i as usize;
            let add = amount * if k == 0 { 1.0 } else { 0.3 } * 1.6;
            self.cap_h[i] = (self.cap_h[i] + add).min(self.cap_max(i));
        }
    }

    fn col_of(&self, x: f32) -> usize {
        (((x - self.area.left()) / CW).round().max(0.0) as usize).min(self.heights.len().saturating_sub(1))
    }

    /// Верх сугроба над точкой `x`.
    fn floor_at(&self, x: f32) -> f32 {
        let Some(drift) = self.drift else { return self.area.bottom() };
        drift.bottom() - 2.0 - self.heights.get(self.col_of(x)).copied().unwrap_or(0.0) * CH
    }

    /// Верх снега на панели над точкой `x`, если точка над панелью.
    fn cap_surface(&self, x: f32) -> Option<f32> {
        let cap = self.cap?;
        (x > cap.x0 && x < cap.x1 - 4.0).then(|| cap.top - self.cap_h.get(self.col_of(x)).copied().unwrap_or(0.0) * CH)
    }

    /// Открыто ли сейчас что-то на весь экран. Windows спрашиваем не чаще раза в секунду.
    fn fullscreen_app(&mut self) -> bool {
        let now = std::time::Instant::now();
        if self.fullscreen_checked.is_none_or(|at| now.duration_since(at).as_secs_f32() >= 1.0) {
            self.fullscreen_checked = Some(now);
            self.fullscreen = fullscreen_now();
        }
        self.fullscreen
    }

    /// Сразу после фона окна: физика и задний слой.
    pub fn begin(&mut self, ctx: &egui::Context, painter: &Painter, client_tier: Option<Tier>) {
        let area = ctx.viewport_rect();
        if (area.width() - self.area.width()).abs() > 1.0 || (area.height() - self.area.height()).abs() > 1.0 {
            self.resize(area);
        }
        self.area = area;
        let (focused, minimized, dt) = ctx.input(|i| {
            (
                i.viewport().focused.unwrap_or(true),
                i.viewport().minimized.unwrap_or(false),
                i.unstable_dt,
            )
        });
        let off = self.mode == WeatherMode::Off;
        // Что-то открыто на весь экран (игра, видео) или окно свёрнуто — снег стоит.
        // Окно видно, но не активно (второй монитор, рядом с клиентом) — снег идёт,
        // но перерисовка реже.
        let fullscreen = !focused && self.fullscreen_app();
        let animate = !minimized && !off && !fullscreen;
        if fullscreen && !minimized {
            // Проверим через секунду, не закрылось ли полноэкранное окно.
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        let target = match self.color {
            SnowColor::White => WHITE,
            SnowColor::Client => client_tier.map_or(WHITE, tier_rgb),
            SnowColor::Tier(tier) => tier_rgb(tier),
        };
        if animate {
            let k = dt.clamp(0.0, 0.05) * MOCKUP_FPS;
            self.step(k, dt.clamp(0.0, 0.05), target);
            if focused {
                ctx.request_repaint();
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(33));
            }
        } else {
            self.color_now = target.map(f32::from);
        }
        self.paint_back(painter, off);
        self.cap_seen = false;
    }

    fn step(&mut self, k: f32, dt: f32, target: [u8; 3]) {
        for (c, t) in self.color_now.iter_mut().zip(target) {
            *c += (f32::from(t) - *c) * (0.04 * k).min(1.0);
        }
        self.t += SPEED * k / 60.0;
        self.clock += f64::from(dt);
        if self.mode == WeatherMode::Auto && self.clock >= self.next_change {
            self.pick_next_weather();
        }
        let (density, fall, wind, gust_rate) = self.weather.params();
        let ease = (0.008 * k).min(1.0);
        self.density += (density - self.density) * ease;
        self.fall += (fall - self.fall) * ease;
        self.gust_rate += (gust_rate - self.gust_rate) * ease;
        if self.rng.next() < self.gust_rate * 0.004 * k {
            self.gust = (0.6 + self.rng.next() * 1.2) * (0.5 + self.gust_rate);
        }
        self.gust *= 0.985_f32.powf(k);
        let wind_target = (wind + self.gust) * self.dir;
        self.wind += (wind_target - self.wind) * (0.02 * k).min(1.0);

        self.step_flakes(k);
        self.step_particles(k);
        self.step_drifts(k);
        self.step_ball(k);
        self.step_snowman(k);
    }

    fn step_flakes(&mut self, k: f32) {
        let w = self.area.width();
        let h = self.area.height();
        let left = self.area.left();
        let top = self.area.top();
        let active = (self.flakes.len() as f32 * self.density).round() as usize;
        let aw = self.wind.abs();
        for i in 0..self.flakes.len() {
            if self.flakes[i].parked {
                if i < active {
                    self.flakes[i] = self.make_flake(false);
                } else {
                    continue;
                }
            }
            let mut f = self.flakes[i];
            f.y += f.vy * SPEED * self.fall * k;
            f.bx += self.wind * (0.35 + f.depth * 0.9) * SPEED * k;
            if f.kx != 0.0 || f.ky != 0.0 {
                f.bx += f.kx * k;
                f.y += f.ky * k;
                let damp = 0.93_f32.powf(k);
                f.kx *= damp;
                f.ky *= damp;
                if f.kx.abs() + f.ky.abs() < 0.05 {
                    f.kx = 0.0;
                    f.ky = 0.0;
                }
            }
            f.x = f.bx + (self.t * f.freq + f.phase).sin() * f.amp * (1.0 - (aw / 5.0).min(0.7));
            // Снежок, который лепят, притягивает снег.
            if let Some(ball_pos) = self.ball.as_ref().filter(|b| b.held).map(|b| b.pos) {
                let (dx, dy) = (ball_pos.x - (left + f.x), ball_pos.y - (top + f.y));
                let d = (dx * dx + dy * dy).sqrt();
                if d < 10.0 {
                    if let Some(ball) = self.ball.as_mut() {
                        ball.size = (ball.size + 0.06 * f32::from(f.size)).min(4.0);
                    }
                    self.flakes[i] = self.make_flake(false);
                    continue;
                }
                if d < 140.0 {
                    let pull = 1.0 - d / 140.0;
                    f.bx += dx * 0.07 * pull * k;
                    f.y += (dy * 0.07 * pull - f.vy * pull * 0.8) * k;
                }
            }
            if self.wind > 0.0 && f.x > w + 40.0 {
                f.bx -= w + 80.0;
                f.x -= w + 80.0;
            }
            if self.wind < 0.0 && f.x < -40.0 {
                f.bx += w + 80.0;
                f.x += w + 80.0;
            }
            let (sx, sy) = (left + f.x, top + f.y);
            if f.catches
                && let Some(surface) = self.cap_surface(sx)
                && sy > surface - 4.0
                && sy < self.cap.map_or(0.0, |c| c.top) + 12.0
            {
                self.land_cap(sx, f32::from(f.size));
                self.flakes[i] = if i >= active { Flake { parked: true, ..f } } else { self.make_flake(false) };
                continue;
            }
            if sy > self.floor_at(sx) {
                self.land(sx, f32::from(f.size));
                self.flakes[i] = if i >= active { Flake { parked: true, ..f } } else { self.make_flake(false) };
                continue;
            }
            if f.x < -400.0 || f.x > w + 400.0 || f.y < -200.0 || f.y > h + 40.0 {
                self.flakes[i] = self.make_flake(false);
                continue;
            }
            self.flakes[i] = f;
        }

        // Порывы ветра: строки `~ ~~`, пролетающие через окно.
        if aw > 1.0 && self.rng.next() < aw * 0.012 * k * (h / 640.0) {
            const TEXTS: [&str; 4] = ["~  ~~ ~~~", "~~~ ~  ~", "- ~~  --- ~", "~ ~~~~"];
            let text = TEXTS[(self.rng.next() * TEXTS.len() as f32) as usize % TEXTS.len()];
            let y = 90.0 + self.rng.next() * (h - 190.0).max(10.0);
            let v = self.wind * (3.0 + self.rng.next() * 2.0);
            self.streaks.push(Streak { x: if self.wind > 0.0 { -160.0 } else { w + 20.0 }, y, v, text });
        }
        self.streaks.retain_mut(|s| {
            s.x += s.v * k;
            s.x > -200.0 && s.x < w + 200.0
        });
    }

    fn step_particles(&mut self, k: f32) {
        let wind = self.wind;
        let bottom = self.area.bottom();
        for list in [&mut self.sparks, &mut self.chunks] {
            list.retain_mut(|p| {
                p.pos.x += (p.vx + wind * 0.4) * k;
                p.pos.y += p.vy * k;
                p.vy += 0.13 * k;
                p.life -= k;
                p.life > 0.0 && p.pos.y < bottom
            });
        }
        let mut landed = Vec::new();
        let t = self.t;
        let mut i = 0;
        while i < self.puffs.len() {
            let p = &mut self.puffs[i];
            p.t += k / 60.0;
            p.vy = (p.vy + 0.05 * k).min(0.5 + p.depth * 0.6);
            p.vx *= 0.96_f32.powf(k);
            p.pos.x += (p.vx + wind * 0.5 + (t * 3.0 + p.phase).sin() * 0.3) * k;
            p.pos.y += p.vy * SPEED * k;
            let (pos, big, catches, vy) = (p.pos, p.big, p.catches, p.vy);
            let amount = if big { 2.0 } else { 1.0 };
            if catches
                && vy > 0.0
                && let Some(surface) = self.cap_surface(pos.x)
                && pos.y > surface - 4.0
                && pos.y < self.cap.map_or(0.0, |c| c.top) + 12.0
            {
                landed.push((pos.x, amount, true));
                self.puffs.swap_remove(i);
                continue;
            }
            if pos.y > self.floor_at(pos.x) {
                landed.push((pos.x, amount, false));
                self.puffs.swap_remove(i);
                continue;
            }
            if pos.x < self.area.left() - 50.0 || pos.x > self.area.right() + 50.0 {
                self.puffs.swap_remove(i);
                continue;
            }
            i += 1;
        }
        for (x, amount, cap) in landed {
            if cap {
                self.land_cap(x, amount);
            } else {
                self.land(x, amount);
            }
        }
    }

    fn step_drifts(&mut self, k: f32) {
        let cols = self.heights.len();
        let aw = self.wind.abs();
        let dir: i64 = if self.wind > 0.0 { 1 } else { -1 };
        let hover = self.pointer.filter(|_| !self.was_down);
        let drift_bottom = self.drift.map_or(self.area.bottom(), |d| d.bottom());
        for i in 0..cols {
            let x = self.area.left() + i as f32 * CW;
            let l = if i > 0 { self.heights[i - 1] } else { self.heights[i] };
            let r = self.heights.get(i + 1).copied().unwrap_or(self.heights[i]);
            let h = self.heights[i];
            self.heights[i] = (h * MELT_FACTOR.powf(k) - MELT_STEP * k + (l + r - 2.0 * h) * 0.02 * k).max(0.0);
            // Ветер переносит снег на подветренную сторону и сдувает пыль с верхушек.
            let j = i as i64 + dir;
            if aw > 1.5 && self.heights[i] > 0.4 && j >= 0 && (j as usize) < cols {
                let j = j as usize;
                let room = drift_cap(j, cols) - self.heights[j];
                let moved = (self.heights[i] - 0.3).min(0.0025 * aw * k).min(room).max(0.0);
                self.heights[i] -= moved;
                self.heights[j] += moved;
                if self.rng.next() < 0.004 * aw * k {
                    let y = drift_bottom - self.heights[i] * CH - 8.0;
                    let vy = -0.6 - self.rng.next();
                    self.sparks.push(Particle { pos: pos2(x, y), vx: self.wind * 0.8, vy, life: 35.0, ch: '.', color: [0, 0, 0] });
                }
            }
            // Курсор над сугробом разгребает его.
            if let Some(p) = hover
                && (x - p.x).abs() < 14.0
                && p.y > drift_bottom - self.heights[i] * CH - 30.0
                && p.y < drift_bottom + 4.0
                && self.heights[i] > 0.2
            {
                self.heights[i] = (self.heights[i] - 0.15 * k).max(0.0);
                if self.rng.next() < 0.35 * k {
                    let vx = (self.rng.next() - 0.5) * 3.0;
                    let vy = -2.0 - self.rng.next() * 2.5;
                    let ch = if self.rng.next() > 0.5 { '*' } else { '.' };
                    let y = drift_bottom - self.heights[i] * CH - 8.0;
                    self.sparks.push(Particle { pos: pos2(x, y), vx, vy, life: 40.0, ch, color: [0, 0, 0] });
                }
            }
        }
        // Снег на панели почти не растекается — бугры держат форму.
        if self.cap.is_some() {
            for i in 1..cols.saturating_sub(1) {
                if self.cap_max(i) > 0.0 && self.cap_max(i - 1) > 0.0 && self.cap_max(i + 1) > 0.0 {
                    let lap = self.cap_h[i - 1] + self.cap_h[i + 1] - 2.0 * self.cap_h[i];
                    self.cap_h[i] += lap * 0.002 * k;
                }
            }
        }
    }

    fn step_ball(&mut self, k: f32) {
        let Some(ball) = self.ball.as_mut() else { return };
        if ball.held {
            return;
        }
        ball.vy += 0.3 * k;
        ball.pos.x += ball.vx * k;
        ball.pos.y += ball.vy * k;
        ball.vx *= 0.99_f32.powf(k);
        let (pos, size, vx) = (ball.pos, ball.size, ball.vx);
        let on_cap = self.cap.is_some_and(|c| pos.x > c.x0 && pos.x < c.x1 && pos.y < c.top + 6.0)
            && self.cap_surface(pos.x).is_some_and(|s| pos.y >= s - 6.0);
        let floor = self.floor_at(pos.x) - 6.0;
        if on_cap || pos.y >= floor || pos.x < self.area.left() - 40.0 || pos.x > self.area.right() + 40.0 {
            let n = (8.0 + size * 10.0) as usize;
            for _ in 0..n {
                let a = -PI * self.rng.next();
                let sp = 1.5 + self.rng.next() * (2.0 + size);
                let ch = ['*', '.', 'o', '8', '·'][(self.rng.next() * 5.0) as usize % 5];
                let life = 50.0 + self.rng.next() * 30.0;
                self.chunks.push(Particle { pos: pos2(pos.x, pos.y - 4.0), vx: a.cos() * sp + vx * 0.3, vy: a.sin() * sp, life, ch, color: [0, 0, 0] });
            }
            if on_cap {
                self.land_cap(pos.x, size * 3.0);
            } else if pos.y >= floor {
                for j in -1..=1 {
                    self.land(pos.x + j as f32 * CW * 2.0, size * 2.0);
                }
            }
            self.ball = None;
        }
    }

    fn step_snowman(&mut self, k: f32) {
        let cols = self.heights.len();
        if cols < 24 || self.drift.is_none() {
            return;
        }
        let (c0, c1) = (cols - 18, cols - 3);
        let (mut hs, mut cs) = (0.0, 0.0);
        for i in c0..=c1 {
            hs += self.heights[i];
            cs += drift_cap(i, cols);
        }
        let fill = if cs > 0.0 { hs / cs } else { 0.0 };
        if self.snowman.is_none() && fill > 0.7 && self.clock > self.snowman_cooldown {
            self.snowman = Some(Snowman { built: 0.0, hat: true, col: cols - 10 });
        }
        if let Some(man) = self.snowman.as_mut()
            && man.built < 1.0
        {
            man.built = (man.built + k / 100.0).min(1.0);
        }
        if self.snowman.is_some() && fill < 0.4 {
            self.crumble_snowman();
        }
        if let Some(hat) = self.hat.as_mut() {
            hat.vy += 0.25 * k;
            hat.pos.x += hat.vx * k;
            hat.pos.y += hat.vy * k;
            hat.rot += hat.vr * k;
            let pos = hat.pos;
            if pos.y > self.floor_at(pos.x) || pos.x < self.area.left() - 60.0 || pos.x > self.area.right() + 60.0 {
                for j in 0..5 {
                    let vx = (self.rng.next() - 0.5) * 2.0;
                    let vy = -1.0 - self.rng.next();
                    self.chunks.push(Particle { pos: pos2(pos.x + j as f32 * 4.0, pos.y - 6.0), vx, vy, life: 40.0, ch: '.', color: [0, 0, 0] });
                }
                self.hat = None;
            }
        }
    }

    /// Нижняя строка снеговика стоит на верхушке сугроба.
    fn snowman_base(&self, man: &Snowman) -> (f32, f32) {
        let drift_bottom = self.drift.map_or(self.area.bottom(), |d| d.bottom());
        let h = self.heights.get(man.col).copied().unwrap_or(0.0).floor();
        let x = self.area.left() + (man.col as f32 - 3.0) * CW;
        (x, drift_bottom - h * CH)
    }

    fn crumble_snowman(&mut self) {
        let Some(man) = self.snowman.take() else { return };
        let (x, base) = self.snowman_base(&man);
        let shown = (man.built * SNOWMAN.len() as f32).ceil() as usize;
        for (r, line) in SNOWMAN.iter().enumerate() {
            let from_bottom = SNOWMAN.len() - 1 - r;
            if from_bottom >= shown || (r == 0 && !man.hat) {
                continue;
            }
            for (c, ch) in line.chars().enumerate() {
                if ch == ' ' {
                    continue;
                }
                let vx = (self.rng.next() - 0.5) * 4.0;
                let vy = -1.0 - self.rng.next() * 3.0;
                let life = 60.0 + self.rng.next() * 40.0;
                let pos = pos2(x + c as f32 * CW, base - (from_bottom + 1) as f32 * CH);
                self.chunks.push(Particle { pos, vx, vy, life, ch, color: [0, 0, 0] });
            }
        }
        for j in -3..=3_i64 {
            let col = man.col as i64 + j;
            self.land(self.area.left() + col as f32 * CW, 2.0);
        }
        self.snowman_box = None;
        self.snowman_cooldown = self.clock + 8.0;
    }

    fn paint_back(&mut self, painter: &Painter, off: bool) {
        let color = self.color_now;
        let left = self.area.left();
        let top = self.area.top();
        let small = font(10.0);

        for f in self.flakes.iter().filter(|f| !f.parked && !off) {
            let pos = pos2(left + f.x, top + f.y);
            let (ch, alpha) = match f.size {
                1 => (if f.phase > 3.0 { "." } else { "·" }, f.alpha * 0.7),
                2 if self.wind.abs() > 2.2 => (if self.wind > 0.0 { "\\" } else { "/" }, f.alpha),
                2 => (if f.phase > 3.5 { "+" } else { "*" }, f.alpha),
                _ => ("*", f.alpha),
            };
            if f.size == 3 {
                painter.circle_filled(pos + egui::vec2(3.0, 6.0), 4.0, snow_alpha(color, 0.12));
            }
            painter.text(pos, Align2::LEFT_TOP, ch, small.clone(), snow_alpha(color, alpha));
        }

        let aw = self.wind.abs();
        for s in &self.streaks {
            painter.text(pos2(left + s.x, top + s.y), Align2::LEFT_TOP, s.text, small.clone(), snow_alpha(color, (aw * 0.05).min(0.22)));
        }
        for p in &self.sparks {
            let c = if p.color == [0, 0, 0] { snow_alpha(color, (p.life / 30.0).min(1.0)) } else { color_alpha(p.color, (p.life / 30.0).min(1.0)) };
            painter.text(p.pos, Align2::LEFT_TOP, p.ch.to_string(), small.clone(), c);
        }
        for p in &self.puffs {
            if p.big {
                painter.circle_filled(p.pos + egui::vec2(3.0, 6.0), 3.5, snow_alpha(color, 0.12));
            }
            painter.text(p.pos, Align2::LEFT_TOP, if p.big { "*" } else { "·" }, small.clone(), snow_alpha(color, 0.55 + p.depth * 0.4));
        }

        // Сугробы.
        if let Some(drift) = self.drift {
            for (i, &h) in self.heights.iter().enumerate() {
                let x = left + i as f32 * CW;
                let full = h.floor() as usize;
                for k in 0..full {
                    let top_row = k + 1 == full;
                    let ch = if top_row && h - (full as f32) < 0.3 {
                        "o"
                    } else if k + 3 > full {
                        "8"
                    } else {
                        "@"
                    };
                    let a = 0.35 + (k as f32 / 14.0) * 0.25 + if top_row { 0.3 } else { 0.0 };
                    painter.text(pos2(x, drift.bottom() - (k + 1) as f32 * CH), Align2::LEFT_TOP, ch, small.clone(), snow_alpha(color, a));
                }
                let fr = h - full as f32;
                if fr > 0.05 {
                    let ch = if fr < 0.35 {
                        "_"
                    } else if fr < 0.7 {
                        "."
                    } else {
                        ":"
                    };
                    painter.text(pos2(x, drift.bottom() - (full + 1) as f32 * CH), Align2::LEFT_TOP, ch, small.clone(), snow_alpha(color, 0.3 + fr * 0.5));
                }
            }
        }

        // Гирлянда: провод `~ +` и лампочки цветов рангов.
        if let Some(band) = self.garland {
            let span = self.span;
            let gy = |x: f32| ((((x - 8.0) % span) / span) * PI).sin() * SAG + band.top() + 1.0;
            let snap = |y: f32| band.top() + ((y - band.top()) / CH).round() * CH;
            let mut x = 8.0;
            while x <= self.area.width() - 8.0 {
                let u = ((x - 8.0) % span) / span;
                let sway = if u < 0.06 { 0.0 } else { (self.t * 2.2 + x * 0.02).sin() * aw.min(5.0) * 0.2 };
                let ch = if u < 0.06 { "+" } else { "~" };
                painter.text(pos2(left + (x / CW).round() * CW, snap(gy(x)) + sway), Align2::LEFT_TOP, ch, small.clone(), WIRE);
                x += CW;
            }
            for b in &mut self.bulbs {
                let swing = (self.t * 2.6 + b.index as f32 * 0.9).sin() * aw.min(5.0) * 0.9 + self.wind * 0.8;
                b.dx += (swing - b.dx) * 0.1;
                b.y = snap(gy(b.x)) + CH;
                let shift = if off { 0 } else { (self.t * 0.7).floor() as usize };
                b.color = TIERS[(b.index + shift) % TIERS.len()].3;
                let wave = if off { 1.0 } else { 0.5 + 0.5 * (self.t * 1.5 + b.index as f32 * 1.7).sin() };
                let glow = if b.off { 0.0 } else { 0.35 + 0.65 * wave * wave * (3.0 - 2.0 * wave) };
                let pos = pos2(left + b.x + b.dx, b.y + b.dx.abs() * 0.15);
                if b.off {
                    painter.text(pos, Align2::LEFT_TOP, "o", small.clone(), color_alpha(b.color, 0.3));
                } else {
                    painter.circle_filled(pos + egui::vec2(3.0, 6.0), 6.0, color_alpha(b.color, 0.18 * glow));
                    painter.text(pos, Align2::LEFT_TOP, "@", small.clone(), color_alpha(b.color, glow));
                }
            }
        }
    }

    /// В конце кадра: щелчки и передний слой (поверх текста).
    pub fn end(&mut self, ctx: &egui::Context, painter: &Painter) {
        if !self.cap_seen {
            self.cap = None;
        }
        let pointer = ctx.pointer_latest_pos();
        if let (Some(now), Some(prev)) = (pointer, self.pointer) {
            self.pointer_delta = now - prev;
        }
        self.pointer = ctx.pointer_hover_pos();
        let off = self.mode == WeatherMode::Off;

        if std::mem::take(&mut self.knock) {
            self.knock_cap();
        }
        let down = std::mem::take(&mut self.down_now) && !off;
        let press = self.press_pos.take();
        if down && !self.was_down {
            if let Some(pos) = press {
                self.press(pos);
            }
        } else if down {
            if let (Some(ball), Some(p)) = (self.ball.as_mut().filter(|b| b.held), pointer) {
                ball.pos = p;
            }
        } else if self.was_down {
            self.release();
        }
        self.was_down = down;
        if self.hit_snowman {
            self.hit_snowman = false;
            self.poke_snowman();
        }
        self.paint_front(painter);
    }

    fn press(&mut self, pos: Pos2) {
        if let Some(b) = self.bulbs.iter_mut().find(|b| (self.area.left() + b.x + b.dx + 3.0 - pos.x).abs() < 9.0 && (b.y + 5.0 - pos.y).abs() < 9.0) {
            b.off = !b.off;
            if !b.off {
                let (x, y, color) = (self.area.left() + b.x, b.y, b.color);
                for k in 0..8 {
                    let vx = (self.rng.next() - 0.5) * 4.0;
                    let vy = -1.0 - self.rng.next() * 2.0;
                    self.sparks.push(Particle { pos: pos2(x, y), vx, vy, life: 45.0, ch: if k % 2 == 0 { '+' } else { '*' }, color });
                }
            }
            return;
        }
        if self.snowman_box.is_some_and(|r| r.expand(4.0).contains(pos)) {
            self.hit_snowman = true;
            return;
        }
        self.ball = Some(Ball { pos, size: 0.1, held: true, vx: 0.0, vy: 0.0 });
        self.down_at = self.clock;
    }

    fn release(&mut self) {
        let Some(ball) = self.ball.as_mut().filter(|b| b.held) else { return };
        // Короткий щелчок — горсть снега из-под курсора.
        if ball.size < 0.2 || self.clock - self.down_at < 0.22 {
            let pos = ball.pos;
            self.ball = None;
            for _ in 0..16 {
                let r = &mut self.rng;
                let a = r.next() * PI * 2.0;
                let sp = r.next() * 2.6;
                self.puffs.push(Puff {
                    pos,
                    vx: a.cos() * sp,
                    vy: a.sin() * sp - 1.2,
                    depth: r.next(),
                    big: r.next() > 0.6,
                    catches: r.next() < 0.6,
                    t: 0.0,
                    phase: r.next() * 6.0,
                });
            }
            return;
        }
        ball.held = false;
        ball.vx = (self.pointer_delta.x * 0.6).clamp(-8.0, 8.0);
        ball.vy = (self.pointer_delta.y * 0.6).clamp(-8.0, 4.0);
    }

    fn knock_cap(&mut self) {
        let Some(cap) = self.cap else { return };
        let mid = (cap.x0 + cap.x1) / 2.0;
        let half = ((cap.x1 - cap.x0) / 2.0).max(1.0);
        for i in 0..self.cap_h.len() {
            let h = self.cap_h[i];
            if h < 0.15 {
                continue;
            }
            let x = self.area.left() + i as f32 * CW;
            let side = (x - mid) / half;
            for k in 0..(h * 1.5).ceil() as usize {
                let vx = side * (0.6 + self.rng.next() * 1.4) + (self.rng.next() - 0.5);
                let vy = -1.2 - self.rng.next() * 1.8;
                let life = 80.0 + self.rng.next() * 30.0;
                let ch = ['8', 'o', '*', '.', '@'][(self.rng.next() * 5.0) as usize % 5];
                self.chunks.push(Particle { pos: pos2(x, cap.top - (k + 1) as f32 * CH), vx, vy, life, ch, color: [0, 0, 0] });
            }
            self.cap_h[i] = 0.0;
        }
    }

    fn poke_snowman(&mut self) {
        let Some(man) = self.snowman.as_ref() else { return };
        if man.hat && man.built >= 1.0 {
            let (x, base) = self.snowman_base(man);
            let side = if self.rng.next() < 0.5 { -1.0 } else { 1.0 };
            let vx = side * (1.5 + self.rng.next() * 2.0);
            let vr = (self.rng.next() - 0.5) * 0.3;
            self.hat = Some(Hat { pos: pos2(x + CW, base - 4.0 * CH), vx, vy: -4.5, rot: 0.0, vr });
            if let Some(man) = self.snowman.as_mut() {
                man.hat = false;
            }
        } else {
            self.crumble_snowman();
        }
    }

    fn paint_front(&mut self, painter: &Painter) {
        let color = self.color_now;
        let small = font(10.0);
        let left = self.area.left();

        // Снег на панели аккаунта: бугры, разные символы и яркость.
        if let Some(cap) = self.cap {
            for i in 0..self.cap_h.len() {
                let h = self.cap_h[i];
                if h <= 0.08 {
                    continue;
                }
                let x = left + i as f32 * CW;
                let v = hash(i as f32, self.cap_seed);
                let full = h.floor() as usize;
                let fr = h - full as f32;
                for k in 0..full {
                    let top_row = k + 1 == full && fr < 0.25;
                    let vk = hash(i as f32 + k as f32 * 31.0, self.cap_seed);
                    let ch = if top_row {
                        if vk > 0.66 {
                            "O"
                        } else if vk > 0.33 {
                            "o"
                        } else {
                            "@"
                        }
                    } else if k == 0 {
                        if vk > 0.5 { "@" } else { "8" }
                    } else if vk > 0.5 {
                        "8"
                    } else {
                        "O"
                    };
                    let a = 0.55 + v * 0.35 + if top_row { 0.1 } else { 0.0 };
                    painter.text(pos2(x, cap.top - (k + 1) as f32 * CH + 3.0), Align2::LEFT_TOP, ch, small.clone(), snow_alpha(color, a));
                }
                if fr > 0.08 {
                    let w = hash(i as f32 * 7.0 + 3.0, self.cap_seed);
                    let ch = match (fr < 0.3, fr < 0.6, w > 0.5) {
                        (true, _, true) => "_",
                        (true, _, false) => ".",
                        (false, true, true) => "o",
                        (false, true, false) => ":",
                        (false, false, true) => "O",
                        (false, false, false) => "o",
                    };
                    painter.text(pos2(x, cap.top - (full + 1) as f32 * CH + 3.0), Align2::LEFT_TOP, ch, small.clone(), snow_alpha(color, 0.4 + fr * 0.4 + v * 0.2));
                }
            }
        }

        // Снеговик.
        self.snowman_box = None;
        if let Some(man) = self.snowman.as_ref() {
            let (x, base) = self.snowman_base(man);
            let shown = (man.built * SNOWMAN.len() as f32).ceil() as usize;
            for (r, line) in SNOWMAN.iter().enumerate() {
                let from_bottom = SNOWMAN.len() - 1 - r;
                if from_bottom >= shown || (r == 0 && !man.hat) {
                    continue;
                }
                let y = base - (from_bottom + 1) as f32 * CH;
                for (c, ch) in line.chars().enumerate() {
                    if ch == ' ' {
                        continue;
                    }
                    let col = if r == 0 {
                        HAT
                    } else if r == 1 && ch == '>' {
                        CARROT
                    } else {
                        snow_alpha(color, 0.92)
                    };
                    painter.text(pos2(x + c as f32 * CW, y), Align2::LEFT_TOP, ch.to_string(), small.clone(), col);
                }
            }
            self.snowman_box = Some(Rect::from_min_max(pos2(x, base - 4.0 * CH), pos2(x + 7.0 * CW, base)));
        }
        if let Some(hat) = &self.hat {
            let galley = painter.layout_no_wrap("_===_".into(), small.clone(), HAT);
            painter.add(TextShape::new(hat.pos, galley, HAT).with_angle(hat.rot));
        }

        // Снежок.
        if let Some(ball) = &self.ball {
            let s = ball.size;
            let ch = if s < 0.8 {
                "o"
            } else if s < 2.0 {
                "O"
            } else {
                "@"
            };
            painter.circle_filled(ball.pos, 6.0 + s * 3.0, snow_alpha(color, 0.12));
            painter.text(ball.pos, Align2::CENTER_CENTER, ch, font(10.0 + s.min(4.0) * 3.0), snow_alpha(color, 0.95));
            if ball.held {
                painter.circle_stroke(ball.pos, 140.0, egui::Stroke::new(1.0, snow_alpha([245.0, 250.0, 255.0], 0.06)));
            }
        }

        for p in &self.chunks {
            let a = (p.life / 30.0).min(0.95);
            let c = if p.color == [0, 0, 0] { snow_alpha(color, a) } else { color_alpha(p.color, a) };
            painter.text(p.pos, Align2::LEFT_TOP, p.ch.to_string(), small.clone(), c);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn season_is_december_to_february() {
        // 2026-12-08, 2027-01-15, 2027-02-28 — зима; 2027-03-01 и 2026-07-01 — нет.
        assert!(in_season(1_796_688_000));
        assert!(in_season(1_799_971_200));
        assert!(in_season(1_803_772_800));
        assert!(!in_season(1_803_859_200));
        assert!(!in_season(1_782_864_000));
    }

    #[test]
    fn settings_keys_round_trip() {
        for mode in [WeatherMode::Auto, WeatherMode::Calm, WeatherMode::Snow, WeatherMode::Wind, WeatherMode::Off] {
            assert_eq!(WeatherMode::from_key(mode.key()), Some(mode));
        }
        for color in [SnowColor::White, SnowColor::Client, SnowColor::Tier(Tier::Gold), SnowColor::Tier(Tier::Challenger)] {
            assert_eq!(SnowColor::from_key(color.key()), Some(color));
        }
        assert_eq!(SnowColor::from_key("нечто"), None);
    }

    #[test]
    fn drifts_are_higher_at_the_edges() {
        let cols = 120;
        assert!(drift_cap(0, cols) > drift_cap(cols / 2, cols) * 2.0);
        assert!(drift_cap(cols - 1, cols) > drift_cap(cols / 2, cols) * 2.0);
    }

    #[test]
    fn wind_is_the_rarest_weather() {
        let mut snow = Snow::default();
        let mut wind = 0;
        for _ in 0..3000 {
            snow.pick_next_weather();
            wind += usize::from(snow.weather == Weather::Wind);
        }
        // Смена всегда на другую погоду, поэтому доли не равны весам, но ветер — реже всех.
        assert!(wind < 1000, "{wind}");
    }
}
