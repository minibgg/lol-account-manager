//! Картинки для карточек: иконки профиля, эмблемы рангов и иконки чемпионов
//! (плюс список чемпионов: их названия и кого можно банить).
//!
//! - **Иконки профиля** — из Data Dragon, официального CDN Riot со статикой игры.
//! - **Эмблемы рангов** — из CommunityDragon (raw.communitydragon.org): там выложены
//!   файлы самого клиента League. В Data Dragon эмблем нет.
//!
//! Каждая картинка скачивается один раз и хранится в кэш-папке
//! (Windows: `%LOCALAPPDATA%\lol-account-manager\images`). API-ключ туда не уходит:
//! это обычные публичные файлы.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use reqwest::{Response, StatusCode};
use tokio::sync::Semaphore;
use tracing::{debug, warn};

use crate::draft::Champion;
use crate::error::{AppError, AppResult};
use crate::riot::{RiotClient, Tier};
use crate::storage::{APP_DIR, DATA_DIR_ENV};

/// Эмблемы в том виде, в каком их показывает клиент League (500×500 px).
const EMBLEM_BASE_URL: &str =
    "https://raw.communitydragon.org/latest/plugins/rcp-fe-lol-shared-components/global/default";

/// Квадратные иконки чемпионов по числовому id (как в клиенте League).
const CHAMPION_ICON_BASE_URL: &str =
    "https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/v1/champion-icons";

/// Все чемпионы: id, русское название и служебное имя.
const CHAMPIONS_URL: &str =
    "https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/ru_ru/v1/champion-summary.json";
/// Копия списка в кэш-папке — чтобы названия были и без сети.
const CHAMPIONS_FILE: &str = "champion-summary-ru.json";
/// С этого id в списке идут копии чемпионов для особых режимов (вторая «Ари» и так далее).
/// Названия у них те же, а банить нужно самих чемпионов.
const CHAMPION_COPIES_FROM: i32 = 10_000;

/// Оригинальные эмблемы весят ~150 КБ, а на карточке занимают ~50 px.
/// В кэш кладём уменьшенные — и места меньше, и выглядят чётче.
const EMBLEM_SIZE: u32 = 128;
/// Иконка чемпиона на строке аккаунта — ~22 px (44 px на экране с масштабом 200%).
const CHAMPION_ICON_SIZE: u32 = 64;

/// Сколько картинок скачивается одновременно.
const PARALLEL_DOWNLOADS: usize = 4;

/// Сколько верим загруженному списку чемпионов и версиям Data Dragon. Программа в трее работает
/// неделями, а за это время выходят новые чемпионы и предметы.
const FRESH_FOR: Duration = Duration::from_secs(6 * 3600);
/// Сети не было, и список чемпионов взят с диска, — новый пробуем загрузить гораздо раньше.
const RETRY_AFTER: Duration = Duration::from_secs(5 * 60);

/// Иконки предмета, который убрали из игры, в новых версиях Data Dragon уже нет. Ищем её на
/// столько версий назад (версия — это патч, за год их двадцать с лишним).
const ITEM_VERSIONS_BACK: [usize; 7] = [0, 2, 5, 9, 14, 20, 28];

/// Арт образа в сетке вкладки «Обои» — ~200 px (400 px на экране с масштабом 200%).
/// Оригинал 1280×720 уменьшаем до 400×225 и храним в кэше JPG-файлом (~25 КБ).
const SKIN_THUMB_WIDTH: u32 = 400;

/// Большой арт в превью «Обоев» — колонка 340 px (680 px с масштабом 200%). Оригинал
/// 1280×720 уменьшаем до 800×450: в памяти он занимает 1,4 МБ вместо 3,7 МБ.
const SKIN_PREVIEW_WIDTH: u32 = 800;

/// Первые 8 байт любого PNG-файла.
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// Первые 3 байта любого JPG-файла.
const JPEG_SIGNATURE: &[u8] = b"\xFF\xD8\xFF";

/// Картинка больше 2 МБ — явно что-то не то (арт образа весит 100–300 КБ).
const MAX_DOWNLOAD: usize = 2 * 1024 * 1024;

/// Какая картинка нужна.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageKey {
    /// Эмблема ранга; `None` — «без ранга».
    Emblem(Option<Tier>),
    /// Иконка чемпиона по его id.
    Champion(i32),
    /// Иконка предмета по его id (Data Dragon).
    Item(i32),
    /// Арт образа, уменьшенный — плитка в сетке «Обоев». Число — id образа.
    SkinThumb(i64),
    /// Арт образа покрупнее (800 px) — превью выбранного образа на «Обоях».
    SkinSplash(i64),
}

impl ImageKey {
    /// Имя файла в кэше.
    fn file_name(self) -> String {
        match self {
            Self::Emblem(tier) => format!("emblem-{}.png", emblem_name(tier)),
            Self::Champion(id) => format!("champion-{id}.png"),
            Self::Item(id) => format!("item-{id}.png"),
            Self::SkinThumb(id) => format!("skin-thumb-{id}.jpg"),
            // «preview», а не прежнее «splash»: в старых файлах кэша — арт целиком (1280 px).
            Self::SkinSplash(id) => format!("skin-preview-{id}.jpg"),
        }
    }

    /// Адрес картинки для egui: по нему egui кэширует готовую текстуру,
    /// а расширение (`.png` / `.jpg`) подсказывает загрузчику формат.
    pub fn uri(self) -> String {
        format!("bytes://{}", self.file_name())
    }

    /// Арты образов — JPG, всё остальное — PNG.
    fn is_jpeg(self) -> bool {
        self.is_skin_art()
    }

    /// Арт образа (вкладка «Обои»). Их тысячи, поэтому окно выгружает из памяти те,
    /// что давно не рисовались (см. `ui::image_store`).
    pub fn is_skin_art(self) -> bool {
        matches!(self, Self::SkinThumb(_) | Self::SkinSplash(_))
    }

    /// Похожи ли байты на картинку нужного формата (а не на страницу с ошибкой).
    fn looks_valid(self, bytes: &[u8]) -> bool {
        bytes.starts_with(if self.is_jpeg() { JPEG_SIGNATURE } else { PNG_SIGNATURE })
    }

    /// Адрес иконки или эмблемы. Адреса артов образов здесь не вычислить — они
    /// приходят из каталога (см. [`ImageCache::set_skin_urls`]).
    fn url(self, ddragon_version: Option<&str>) -> String {
        match self {
            Self::Emblem(tier) => format!("{EMBLEM_BASE_URL}/{}.png", emblem_name(tier)),
            Self::Champion(id) => format!("{CHAMPION_ICON_BASE_URL}/{id}.png"),
            Self::Item(id) => RiotClient::item_icon_url(ddragon_version.unwrap_or_default(), id),
            Self::SkinThumb(_) | Self::SkinSplash(_) => String::new(),
        }
    }
}

fn emblem_name(tier: Option<Tier>) -> String {
    // map_or(значение для None, функция для Some).
    tier.map_or_else(|| "unranked".to_string(), |t| t.api_name().to_lowercase())
}

/// Байты PNG. Обёртка нужна ради `Debug`: печатать килобайты картинки
/// в отладочный вывод незачем — печатаем только размер.
#[derive(Clone)]
pub struct ImageBytes(pub Arc<[u8]>);

impl fmt::Debug for ImageBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ImageBytes({} байт)", self.0.len())
    }
}

/// Папка кэша картинок. При `LOLAM_DATA_DIR` (тесты) — внутри неё.
pub fn default_cache_dir() -> PathBuf {
    match std::env::var_os(DATA_DIR_ENV) {
        Some(dir) => PathBuf::from(dir).join("images"),
        None => dirs::cache_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(APP_DIR)
            .join("images"),
    }
}

/// Загруженное из сети и до какого момента оно свежее.
struct Aging<T> {
    value: Arc<T>,
    until: Instant,
}

impl<T> Aging<T> {
    fn new(value: T, fresh_for: Duration) -> Self {
        Self { value: Arc::new(value), until: Instant::now() + fresh_for }
    }
}

/// Ячейка для такого значения. Замок tokio можно держать, пока ждёшь сеть: остальные дождутся
/// этой же загрузки, а не начнут свою.
type Slot<T> = Arc<tokio::sync::Mutex<Option<Aging<T>>>>;

/// Значение из ячейки. Пустую заполняем (не вышло — следующий попробует снова). Устаревшее
/// отдаём сразу, а новое загружаем в фоне: ждать ради него сеть незачем.
async fn fresh<T, F>(slot: &Slot<T>, load: impl FnOnce() -> F) -> AppResult<Arc<T>>
where
    T: Send + Sync + 'static,
    F: Future<Output = AppResult<Aging<T>>> + Send + 'static,
{
    let mut known = slot.lock().await;
    let Some(old) = known.as_mut() else {
        let loaded = load().await?;
        let value = Arc::clone(&loaded.value);
        *known = Some(loaded);
        return Ok(value);
    };
    let value = Arc::clone(&old.value);
    if Instant::now() >= old.until {
        old.until = Instant::now() + RETRY_AFTER; // пока идёт эта загрузка, вторую не начинаем
        let (slot, loading) = (Arc::clone(slot), load());
        tokio::spawn(async move {
            if let Ok(loaded) = loading.await {
                *slot.lock().await = Some(loaded);
            }
        });
    }
    Ok(value)
}

/// Скачивание и кэш картинок. Клонирование дешёвое: внутри указатели.
#[derive(Clone)]
pub struct ImageCache {
    dir: PathBuf,
    http: reqwest::Client,
    /// Нужен только для версий Data Dragon (без ключа).
    riot: RiotClient,
    /// Версии Data Dragon, новые первыми.
    versions: Slot<Vec<String>>,
    /// Список чемпионов (см. [`Self::champion_names`]).
    champions: Slot<ChampionList>,
    /// Предметы, чьих иконок нет ни в одной из версий, где мы искали: первый адрес каждого.
    missing_items: Arc<Mutex<HashSet<String>>>,
    /// Адреса артов образов по id — заполняются, когда загрузился каталог «Обоев».
    skin_urls: Arc<RwLock<HashMap<i64, String>>>,
    slots: Arc<Semaphore>,
}

impl ImageCache {
    pub fn new(dir: PathBuf, riot: RiotClient) -> AppResult<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("lol-account-manager/", env!("CARGO_PKG_VERSION")))
            .https_only(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self {
            dir,
            http,
            riot,
            versions: Arc::default(),
            champions: Arc::default(),
            missing_items: Arc::default(),
            skin_urls: Arc::default(),
            slots: Arc::new(Semaphore::new(PARALLEL_DOWNLOADS)),
        })
    }

    /// Запомнить адреса артов образов (id → адрес) из каталога «Обоев».
    pub fn set_skin_urls(&self, urls: HashMap<i64, String>) {
        *self.skin_urls.write().unwrap_or_else(PoisonError::into_inner) = urls;
    }

    fn skin_url(&self, id: i64) -> AppResult<String> {
        self.skin_urls
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
            .ok_or_else(|| AppError::Image("у этого образа нет арта".into()))
    }

    /// Русские названия чемпионов по id.
    pub async fn champion_names(&self) -> AppResult<Arc<HashMap<i32, String>>> {
        Ok(Arc::clone(&self.champion_list().await?.names))
    }

    /// Чемпионы по алфавиту — чтобы выбрать, кого банить.
    pub async fn champions(&self) -> AppResult<Vec<Champion>> {
        Ok(self.champion_list().await?.champions.clone())
    }

    async fn champion_list(&self) -> AppResult<Arc<ChampionList>> {
        fresh(&self.champions, || self.clone().load_champions()).await
    }

    /// Свежий список берём из сети (появляются новые чемпионы) и кладём копию на диск; без
    /// сети — читаем копию.
    async fn load_champions(self) -> AppResult<Aging<ChampionList>> {
        let path = self.dir.join(CHAMPIONS_FILE);
        let downloaded = async {
            let bytes = self.http.get(CHAMPIONS_URL).send().await?.error_for_status()?.bytes().await?;
            if bytes.len() > MAX_DOWNLOAD {
                return Err(AppError::Decode("список чемпионов слишком большой".into()));
            }
            // Сначала разбираем: испорченный ответ не должен затереть хорошую копию.
            let list = parse_champions(&bytes)?;
            if let Err(e) = save_atomically(&self.dir, &path, &bytes).await {
                warn!(error = %e, "не удалось сохранить список чемпионов");
            }
            Ok(list)
        }
        .await;
        match downloaded {
            Ok(list) => Ok(Aging::new(list, FRESH_FOR)),
            Err(e) => {
                debug!(error = %e, "список чемпионов не скачался — берём копию с диска");
                let bytes = tokio::fs::read(&path).await.map_err(|_| e)?;
                Ok(Aging::new(parse_champions(&bytes)?, RETRY_AFTER))
            }
        }
    }

    /// Где искать иконку предмета: сначала в новой версии Data Dragon, потом в прежних.
    async fn item_urls(&self, id: i32) -> AppResult<Vec<String>> {
        let versions = fresh(&self.versions, || {
            let riot = self.riot.clone();
            async move { Ok(Aging::new(riot.ddragon_versions().await?, FRESH_FOR)) }
        })
        .await?;
        Ok(ITEM_VERSIONS_BACK
            .iter()
            .filter_map(|back| versions.get(*back))
            .map(|version| ImageKey::Item(id).url(Some(version)))
            .collect())
    }

    /// Первый адрес, по которому картинка есть. Чего нет, на то CommunityDragon отвечает 404, а
    /// Data Dragon — 403.
    async fn first_found(&self, urls: &[String]) -> AppResult<Option<Response>> {
        for url in urls {
            debug!(%url, "скачиваем картинку");
            let response = self.http.get(url).send().await?;
            if !matches!(response.status(), StatusCode::NOT_FOUND | StatusCode::FORBIDDEN) {
                return Ok(Some(response));
            }
        }
        Ok(None)
    }

    fn missing_items(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.missing_items.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Байты картинки (PNG, у артов образов — JPG): из кэша, а если там нет —
    /// скачать и сохранить.
    pub async fn load(&self, key: ImageKey) -> AppResult<ImageBytes> {
        let path = self.dir.join(key.file_name());

        // 1. Уже в кэше? Испорченный файл просто скачаем заново.
        if let Ok(bytes) = tokio::fs::read(&path).await
            && key.looks_valid(&bytes)
        {
            return Ok(ImageBytes(bytes.into()));
        }

        // 2. Скачать. Пропуск семафора держим до конца функции (`_slot`).
        let _slot = self.slots.acquire().await.ok();
        let urls = match key {
            ImageKey::Item(id) => self.item_urls(id).await?,
            ImageKey::Emblem(_) | ImageKey::Champion(_) => vec![key.url(None)],
            ImageKey::SkinThumb(id) | ImageKey::SkinSplash(id) => vec![self.skin_url(id)?],
        };
        let missing = || AppError::Image("её нет на сервере".into());
        // Окно просит картинку раз в минуту. Искали и не нашли — до новой версии не ищем.
        if urls.first().is_some_and(|url| self.missing_items().contains(url)) {
            return Err(missing());
        }
        let Some(response) = self.first_found(&urls).await? else {
            if matches!(key, ImageKey::Item(_)) {
                self.missing_items().extend(urls.into_iter().take(1));
            }
            return Err(missing());
        };
        let bytes = response.error_for_status()?.bytes().await?;
        if bytes.len() > MAX_DOWNLOAD || !key.looks_valid(&bytes) {
            return Err(AppError::Image("сервер прислал не картинку".into()));
        }

        // 3. Эмблемы, иконки и арты для сетки уменьшаем. Декодирование и масштабирование —
        //    работа для процессора на десятки миллисекунд, поэтому в пуле блокирующих задач.
        let shrink = match key {
            ImageKey::Emblem(_) => Some(Shrink::Png(EMBLEM_SIZE)),
            ImageKey::Champion(_) => Some(Shrink::Png(CHAMPION_ICON_SIZE)),
            ImageKey::SkinThumb(_) => Some(Shrink::Jpeg(SKIN_THUMB_WIDTH)),
            ImageKey::SkinSplash(_) => Some(Shrink::Jpeg(SKIN_PREVIEW_WIDTH)),
            ImageKey::Item(_) => None,
        };
        let bytes: Vec<u8> = match shrink {
            Some(shrink) => tokio::task::spawn_blocking(move || match shrink {
                Shrink::Png(size) => shrink_png(&bytes, size),
                Shrink::Jpeg(width) => shrink_jpeg(&bytes, width),
            })
            .await
            .map_err(|_| AppError::Internal("уменьшение картинки аварийно завершилось".into()))??,
            None => bytes.to_vec(),
        };

        // 4. В кэш. Не получилось — не страшно: в следующий раз скачаем снова.
        if let Err(e) = save_atomically(&self.dir, &path, &bytes).await {
            warn!(error = %e, file = %path.display(), "не удалось сохранить картинку в кэш");
        }
        Ok(ImageBytes(bytes.into()))
    }
}

/// То, что нужно программе из `champion-summary.json`.
#[derive(Debug)]
struct ChampionList {
    /// id → название. Здесь и копии для особых режимов: их id тоже встречаются в играх.
    names: Arc<HashMap<i32, String>>,
    /// Сами чемпионы, без копий, по алфавиту.
    champions: Vec<Champion>,
}

/// Разбирает `champion-summary.json`. id -1 — служебная запись «нет чемпиона».
fn parse_champions(bytes: &[u8]) -> AppResult<ChampionList> {
    #[derive(serde::Deserialize)]
    struct Entry {
        id: i32,
        name: String,
        /// «MonkeyKing», «LeeSin».
        #[serde(default)]
        alias: String,
    }
    let mut list: Vec<Entry> = serde_json::from_slice(bytes).map_err(|e| AppError::Decode(e.to_string()))?;
    list.retain(|c| c.id > 0);
    let mut champions: Vec<Champion> = list
        .iter()
        .filter(|c| c.id < CHAMPION_COPIES_FROM)
        .map(|c| Champion { id: c.id, name: c.name.to_lowercase(), english: english_name(&c.alias) })
        .collect();
    // «ё» по коду стоит после «я» — без замены «ёнэ» оказался бы в самом конце.
    champions.sort_by_cached_key(|c| c.name.replace('ё', "е"));
    let names = list.into_iter().map(|c| (c.id, c.name)).collect();
    Ok(ChampionList { names: Arc::new(names), champions })
}

/// Английское имя из служебного: «LeeSin» → «lee sin».
fn english_name(alias: &str) -> String {
    /// Те, у кого служебное имя от настоящего отличается.
    const OTHER: [(&str, &str); 13] = [
        ("Belveth", "bel'veth"),
        ("Chogath", "cho'gath"),
        ("DrMundo", "dr. mundo"),
        ("FiddleSticks", "fiddlesticks"),
        ("KSante", "k'sante"),
        ("Kaisa", "kai'sa"),
        ("Khazix", "kha'zix"),
        ("KogMaw", "kog'maw"),
        ("MonkeyKing", "wukong"),
        ("Nunu", "nunu & willump"),
        ("RekSai", "rek'sai"),
        ("Renata", "renata glasc"),
        ("Velkoz", "vel'koz"),
    ];
    if let Some((_, name)) = OTHER.iter().find(|(other, _)| *other == alias) {
        return (*name).to_string();
    }
    let mut name = String::new();
    let mut after_small = false;
    for c in alias.chars() {
        if c.is_uppercase() && after_small {
            name.push(' ');
        }
        after_small = c.is_lowercase();
        name.extend(c.to_lowercase());
    }
    name
}

/// Как уменьшить скачанную картинку.
#[derive(Clone, Copy)]
enum Shrink {
    /// Обрезать прозрачные поля до квадрата и уменьшить до N×N (эмблемы, иконки).
    Png(u32),
    /// Уменьшить до ширины N с сохранением пропорций и сохранить JPG (арты образов).
    Jpeg(u32),
}

/// Уменьшить JPG до ширины `width` (высота — по пропорциям) и снова сжать в JPG.
fn shrink_jpeg(bytes: &[u8], width: u32) -> AppResult<Vec<u8>> {
    let image_error = |e: image::ImageError| AppError::Image(e.to_string());
    let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg).map_err(image_error)?;
    // resize вписывает картинку в рамку width×width, не искажая: 1280×720 → 400×225.
    let small = image.resize(width, width, image::imageops::FilterType::Triangle);
    let mut out = Vec::new();
    // Качество 85 — на глаз как оригинал, а файл в разы меньше.
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
    image::DynamicImage::ImageRgb8(small.to_rgb8())
        .write_with_encoder(encoder)
        .map_err(image_error)?;
    Ok(out)
}

/// Пиксели прозрачнее этого считаем пустыми полями (слабое свечение вокруг эмблемы).
const ALPHA_THRESHOLD: u8 = 24;

/// Обрезать прозрачные поля (оставив квадрат) и уменьшить до `size`×`size`.
fn shrink_png(bytes: &[u8], size: u32) -> AppResult<Vec<u8>> {
    let image_error = |e: image::ImageError| AppError::Image(e.to_string());
    let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).map_err(image_error)?;
    let (x, y, side) = square_content_bounds(&image.to_rgba8());
    let image = image.crop_imm(x, y, side, side);
    // Lanczos3 — качественный фильтр: мелкие детали эмблемы не превращаются в «лесенку».
    let small = image.resize(size, size, image::imageops::FilterType::Lanczos3);
    let mut out = Vec::new();
    small
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .map_err(image_error)?;
    Ok(out)
}

/// Квадрат вокруг непрозрачной части картинки: (x, y, сторона).
/// Квадрат — потому что egui растягивает картинку на всю отведённую клетку,
/// а клетка у эмблемы квадратная: неквадратная картинка исказилась бы.
fn square_content_bounds(rgba: &image::RgbaImage) -> (u32, u32, u32) {
    let (width, height) = rgba.dimensions();
    let (mut x0, mut y0, mut x1, mut y1) = (width, height, 0, 0);
    for (x, y, pixel) in rgba.enumerate_pixels() {
        if pixel[3] > ALPHA_THRESHOLD {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    }
    if x0 > x1 || y0 > y1 {
        return (0, 0, width.min(height)); // картинка целиком прозрачная — не трогаем
    }
    // Сторона — по большему из размеров содержимого, но не больше самой картинки.
    let side = (x1 - x0 + 1).max(y1 - y0 + 1).min(width).min(height);
    // Центрируем квадрат на содержимом и сдвигаем внутрь картинки, если вылез за край.
    // saturating_sub — вычитание без ухода ниже нуля (у u32 отрицательных чисел нет).
    let center = |lo: u32, hi: u32| (lo + hi) / 2;
    let x = center(x0, x1).saturating_sub(side / 2).min(width - side);
    let y = center(y0, y1).saturating_sub(side / 2).min(height - side);
    (x, y, side)
}

/// Сначала во временный файл, потом переименовать: если программа закроется посреди
/// записи, в кэше не останется обрезанной картинки.
async fn save_atomically(dir: &Path, path: &Path, bytes: &[u8]) -> AppResult<()> {
    tokio::fs::create_dir_all(dir).await?;
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    tokio::fs::write(&tmp, bytes).await?;
    if let Err(e) = tokio::fs::rename(&tmp, path).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_map_to_files_and_urls() {
        assert_eq!(ImageKey::Item(3031).uri(), "bytes://item-3031.png");
        assert_eq!(
            ImageKey::Item(3031).url(Some("16.21.1")),
            "https://ddragon.leagueoflegends.com/cdn/16.21.1/img/item/3031.png"
        );
        assert_eq!(ImageKey::Emblem(Some(Tier::Grandmaster)).file_name(), "emblem-grandmaster.png");
        assert_eq!(ImageKey::Emblem(None).file_name(), "emblem-unranked.png");
        assert!(
            ImageKey::Emblem(Some(Tier::Gold))
                .url(None)
                .ends_with("/global/default/gold.png")
        );
        assert_eq!(ImageKey::Champion(42).file_name(), "champion-42.png");
        assert_eq!(
            ImageKey::Item(3031).url(Some("16.22.1")),
            "https://ddragon.leagueoflegends.com/cdn/16.22.1/img/item/3031.png"
        );
        assert!(ImageKey::Champion(42).url(None).ends_with("/v1/champion-icons/42.png"));
    }

    /// Устаревшее значение отдаём сразу, а новое подгружается в фоне. Не загрузилось — остаётся
    /// прежнее.
    #[tokio::test]
    async fn stale_values_are_refreshed_in_the_background() {
        let slot: Slot<u32> = Arc::default();
        let loaded = |value| async move { Ok(Aging::new(value, FRESH_FOR)) };
        let failed = || async { Err(AppError::Image("нет сети".into())) };
        assert!(fresh(&slot, failed).await.is_err());
        assert_eq!(*fresh(&slot, || loaded(1)).await.unwrap(), 1, "после неудачи пробуем снова");
        assert_eq!(*fresh(&slot, || loaded(2)).await.unwrap(), 1, "свежее не перезагружаем");

        let expire = async || slot.lock().await.as_mut().unwrap().until = Instant::now();
        expire().await;
        assert_eq!(*fresh(&slot, failed).await.unwrap(), 1);
        tokio::task::yield_now().await;
        expire().await;
        assert_eq!(*fresh(&slot, || loaded(3)).await.unwrap(), 1);
        tokio::task::yield_now().await;
        assert_eq!(*fresh(&slot, || loaded(4)).await.unwrap(), 3);
    }

    #[test]
    fn parses_champions() {
        let json = r#"[{"id": -1, "name": "Нет", "alias": "None"},
                       {"id": 42, "name": "Корки", "alias": "Corki", "squarePortraitPath": "/x.png"},
                       {"id": 777, "name": "Ёнэ", "alias": "Yone"},
                       {"id": 103, "name": "Ари", "alias": "Ahri"},
                       {"id": 60103, "name": "Ари", "alias": "Jade_Ahri"}]"#;
        let list = parse_champions(json.as_bytes()).unwrap();
        assert_eq!(list.names.len(), 4);
        assert_eq!(list.names[&42], "Корки");
        assert_eq!(list.names[&60103], "Ари", "копия из особого режима встречается в играх");
        let champions: Vec<_> = list.champions.iter().map(|c| (c.id, c.name.as_str(), c.english.as_str())).collect();
        assert_eq!(champions, [(103, "ари", "ahri"), (777, "ёнэ", "yone"), (42, "корки", "corki")]);
        assert!(parse_champions(b"not json").is_err());
    }

    #[test]
    fn english_champion_names() {
        for (alias, name) in [
            ("Draven", "draven"),
            ("LeeSin", "lee sin"),
            ("JarvanIV", "jarvan iv"),
            ("MonkeyKing", "wukong"),
            ("KSante", "k'sante"),
            ("FiddleSticks", "fiddlesticks"),
            ("", ""),
        ] {
            assert_eq!(english_name(alias), name);
        }
    }

    #[test]
    fn shrinks_png_and_debug_hides_bytes() {
        // Картинка 300×300 → 128×128, на выходе снова PNG.
        let big = image::RgbaImage::from_pixel(300, 300, image::Rgba([200, 170, 110, 255]));
        let mut png = Vec::new();
        image::DynamicImage::from(big)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let small = shrink_png(&png, 128).unwrap();
        assert!(small.starts_with(PNG_SIGNATURE));
        let decoded = image::load_from_memory(&small).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (128, 128));

        let debug = format!("{:?}", ImageBytes(small.into()));
        assert!(debug.starts_with("ImageBytes(") && debug.ends_with(" байт)"), "{debug}");
    }

    #[test]
    fn shrinks_skin_art_to_jpeg_thumbnail() {
        // «Сплэш» 1280×720 → миниатюра 400×225, снова JPG.
        let splash = image::RgbImage::from_pixel(1280, 720, image::Rgb([120, 60, 200]));
        let mut jpg = Vec::new();
        image::DynamicImage::from(splash)
            .write_to(&mut std::io::Cursor::new(&mut jpg), image::ImageFormat::Jpeg)
            .unwrap();
        let key = ImageKey::SkinThumb(103001);
        assert!(key.looks_valid(&jpg));
        assert!(!key.looks_valid(PNG_SIGNATURE), "PNG вместо JPG не принимаем");
        let thumb = shrink_jpeg(&jpg, SKIN_THUMB_WIDTH).unwrap();
        assert!(thumb.starts_with(JPEG_SIGNATURE));
        let decoded = image::load_from_memory(&thumb).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (400, 225));
        assert_eq!(key.uri(), "bytes://skin-thumb-103001.jpg");
        assert_eq!(ImageKey::SkinSplash(7).file_name(), "skin-preview-7.jpg");
    }

    #[test]
    fn crops_transparent_margins_to_a_square() {
        // Картинка 500×500, непрозрачная только полоса 200×100 в точке (150, 250).
        let mut img = image::RgbaImage::new(500, 500);
        for x in 150..350 {
            for y in 250..350 {
                img.put_pixel(x, y, image::Rgba([255, 255, 255, 255]));
            }
        }
        // Квадрат 200×200 с центром в центре полосы (249, 299).
        assert_eq!(square_content_bounds(&img), (149, 199, 200));
        // Содержимое у края: квадрат сдвигается внутрь картинки.
        let mut edge = image::RgbaImage::new(100, 100);
        for x in 0..100 {
            edge.put_pixel(x, 99, image::Rgba([255, 255, 255, 255]));
        }
        assert_eq!(square_content_bounds(&edge), (0, 0, 100));
        // Полностью прозрачная — без изменений.
        assert_eq!(square_content_bounds(&image::RgbaImage::new(40, 30)), (0, 0, 30));
    }

    /// Настоящая загрузка из сети во временную папку.
    #[tokio::test]
    #[ignore = "нужен интернет"]
    async fn downloads_icon_and_emblem_live() {
        let dir = std::env::temp_dir().join(format!("lolam-images-{}", uuid::Uuid::new_v4().simple()));
        let cache = ImageCache::new(dir.clone(), RiotClient::new().unwrap()).unwrap();
        // 3097 из игры убрали: его иконка есть только в прежних версиях Data Dragon.
        for key in [ImageKey::Item(3031), ImageKey::Item(3097), ImageKey::Emblem(Some(Tier::Gold)), ImageKey::Emblem(None)] {
            let bytes = cache.load(key).await.unwrap();
            assert!(bytes.0.starts_with(PNG_SIGNATURE), "{key:?}");
            assert!(dir.join(key.file_name()).is_file(), "{key:?} в кэше");
        }
        // Второй раз — из кэша (тот же результат).
        let again = cache.load(ImageKey::Emblem(Some(Tier::Gold))).await.unwrap();
        assert!(again.0.starts_with(PNG_SIGNATURE));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
