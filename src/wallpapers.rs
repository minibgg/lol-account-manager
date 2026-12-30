//! Каталог образов (skins) для вкладки «Обои».
//!
//! Данные берём из CommunityDragon — это открытая выгрузка игровых данных Riot,
//! без ключа и без лимитов. Нужны четыре файла: список чемпионов и список образов,
//! по-английски и по-русски. Из них собираем плоский список образов с артами,
//! по которому можно искать (по имени чемпиона, имени образа или числовому id),
//! а затем поставить выбранный образ фоном профиля
//! (см. [`crate::lcu::LcuClient::set_background_skin`]).
//!
//! Сами игровые файлы приложение не трогает: один POST к локальному клиенту —
//! и всё (как это делает проект league-bg-changer, который взят за основу).

use std::collections::HashMap;
use std::time::Duration;

use serde::Deserialize;
use tracing::debug;

use crate::error::AppResult;

/// Откуда берём данные (последняя версия, глобальная выгрузка).
const BASE: &str = "https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global";

/// Номера чемпионов отсюда и выше — копии для особых режимов («Классическая Энни»). Фоном профиля
/// их образы не поставить.
const MODE_COPIES: i64 = 10_000;

/// Так в файлах CommunityDragon начинаются пути к картинкам.
const ASSET_PREFIX: &str = "/lol-game-data/assets/";

/// Один образ в каталоге.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skin {
    /// id образа — его и отправляем клиенту.
    pub id: i64,
    /// Название образа: «Ари Династии». У базового образа — имя чемпиона.
    pub title: String,
    /// Чемпион: «Ари».
    pub champion: String,
    /// Адрес арта (центрированный сплэш 1280×720, JPG). `None` — арта нет.
    pub splash_url: Option<String>,
    /// По чему ищем — имена чемпиона и образа (рус. и англ.), уже в нижнем регистре.
    search: Vec<String>,
}

impl Skin {
    /// Все имена образа и его чемпиона (рус. и англ.) в нижнем регистре — для поиска
    /// в других окнах (например, в «Коллекции»).
    pub fn names(&self) -> &[String] {
        &self.search
    }

    /// Образ с заданными именами — для тестов других модулей.
    #[cfg(test)]
    pub fn for_test(id: i64, title: &str, champion: &str, names: &[&str]) -> Self {
        Self {
            id,
            title: title.to_string(),
            champion: champion.to_string(),
            splash_url: None,
            search: names.iter().map(|n| n.to_lowercase()).collect(),
        }
    }

    /// Подходит ли образ под запрос: точное совпадение по числовому id либо подстрока
    /// в любом из имён. Пустой запрос подходит всем (показываем весь каталог).
    pub fn matches(&self, query: &str) -> bool {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return true;
        }
        if q.parse::<i64>().is_ok_and(|n| n == self.id) {
            return true;
        }
        self.search.iter().any(|name| name.contains(&q))
    }
}

/// Путь из файла CommunityDragon → адрес картинки. На сервере все пути в нижнем регистре.
fn asset_url(path: &str) -> Option<String> {
    let relative = path.strip_prefix(ASSET_PREFIX)?;
    Some(format!("{BASE}/default/{}", relative.to_lowercase()))
}

/// Загрузить весь каталог образов из CommunityDragon.
pub async fn load() -> AppResult<Vec<Skin>> {
    let http = reqwest::Client::builder()
        .user_agent(concat!("lol-account-manager/", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()?;

    // Четыре файла: чемпионы и образы, по-английски и по-русски.
    let champs_en = fetch(&http, "default/v1/champion-summary.json").await?;
    let skins_en = fetch(&http, "default/v1/skins.json").await?;
    let champs_ru = fetch(&http, "ru_ru/v1/champion-summary.json").await?;
    let skins_ru = fetch(&http, "ru_ru/v1/skins.json").await?;

    let skins = build(champs_en, skins_en, champs_ru, skins_ru);
    debug!(count = skins.len(), "каталог образов загружен");
    Ok(skins)
}

/// Элемент с полями `id` и `name` (так выглядят и чемпион, и образ). У образа есть
/// ещё путь к арту. Остальные поля в файлах нам не нужны — serde их пропустит.
#[derive(Debug, Deserialize)]
struct NamedById {
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "splashPath")]
    splash_path: Option<String>,
    #[serde(default, rename = "questSkinInfo")]
    stages: Option<Stages>,
}

/// Ступени одного образа: «Великая легенда Ари» → «Бессмертная легенда Ари». У каждой свой id.
#[derive(Debug, Deserialize)]
struct Stages {
    #[serde(default)]
    tiers: Vec<NamedById>,
}

/// Файл CommunityDragon бывает массивом (чемпионы) или объектом id→элемент (образы).
/// `#[serde(untagged)]` — пробуем сначала массив, потом объект.
#[derive(Deserialize)]
#[serde(untagged)]
enum Listing {
    List(Vec<NamedById>),
    Map(HashMap<String, NamedById>),
}

impl Listing {
    /// Всё одним списком. Старшие ступени образа лежат внутри него — достаём и их.
    fn into_vec(self) -> Vec<NamedById> {
        let items = match self {
            Self::List(v) => v,
            Self::Map(m) => m.into_values().collect(),
        };
        let mut all = Vec::with_capacity(items.len());
        for mut item in items {
            // Первая ступень — это сам образ, он в списке и так есть.
            let stages = item.stages.take().map(|s| s.tiers).unwrap_or_default();
            all.extend(stages.into_iter().filter(|stage| stage.id != item.id));
            all.push(item);
        }
        all
    }
}

async fn fetch(http: &reqwest::Client, path: &str) -> AppResult<Vec<NamedById>> {
    let url = format!("{BASE}/{path}");
    let listing: Listing = http.get(&url).send().await?.error_for_status()?.json().await?;
    Ok(listing.into_vec())
}

/// Собрать список образов из четырёх выгрузок. Основа — английский список образов
/// (в нём пути к артам); показываем русские названия, ищем по обоим языкам.
fn build(
    champs_en: Vec<NamedById>,
    skins_en: Vec<NamedById>,
    champs_ru: Vec<NamedById>,
    skins_ru: Vec<NamedById>,
) -> Vec<Skin> {
    let names_en = by_id(champs_en);
    let names_ru = by_id(champs_ru);
    let skin_ru = by_id(skins_ru);

    let mut skins: Vec<Skin> = skins_en
        .into_iter()
        // id -1 и прочий мусор без имени пропускаем.
        .filter(|s| s.id > 0 && s.id / 1000 < MODE_COPIES && !s.name.is_empty())
        .map(|skin| {
            // id образа = id чемпиона * 1000 + номер образа.
            let champ_id = skin.id / 1000;
            let champ_en = names_en.get(&champ_id);
            let champ_ru = names_ru.get(&champ_id);
            let title_ru = skin_ru.get(&skin.id);
            let mut search = vec![skin.name.to_lowercase()];
            for name in [champ_en, champ_ru, title_ru].into_iter().flatten() {
                let lower = name.to_lowercase();
                if !search.contains(&lower) {
                    search.push(lower);
                }
            }
            Skin {
                id: skin.id,
                title: title_ru.unwrap_or(&skin.name).clone(),
                champion: champ_ru.or(champ_en).cloned().unwrap_or_default(),
                splash_url: skin.splash_path.as_deref().and_then(asset_url),
                search,
            }
        })
        .collect();

    // По чемпиону, внутри — по порядку выхода образов (id растёт).
    skins.sort_by_cached_key(|s| (s.champion.to_lowercase(), s.id));
    skins.dedup_by_key(|s| s.id);
    skins
}

fn by_id(items: Vec<NamedById>) -> HashMap<i64, String> {
    items.into_iter().filter(|i| !i.name.is_empty()).map(|i| (i.id, i.name)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(id: i64, name: &str) -> NamedById {
        NamedById { id, name: name.to_string(), splash_path: None, stages: None }
    }

    #[test]
    fn asset_paths_become_lowercase_urls() {
        let path = "/lol-game-data/assets/ASSETS/Characters/Ahri/Skins/Skin01/Images/ahri_splash_centered_1.jpg";
        assert_eq!(
            asset_url(path).unwrap(),
            "https://raw.communitydragon.org/latest/plugins/rcp-be-lol-game-data/global/default/assets/characters/ahri/skins/skin01/images/ahri_splash_centered_1.jpg"
        );
        assert_eq!(asset_url("/something/else.jpg"), None);
    }

    #[test]
    fn builds_and_searches() {
        let champs_en = vec![named(103, "Ahri")];
        let champs_ru = vec![named(103, "Ари")];
        let mut kda_en = named(103001, "K/DA ALL OUT Ahri");
        kda_en.splash_path = Some("/lol-game-data/assets/ASSETS/X.jpg".into());
        // Мусорный id -1 и образ копии чемпиона для особого режима в каталог не попадают.
        let skins_en = vec![named(103000, "Ahri"), kda_en, named(-1, "None"), named(60_001_301, "Classic Annie")];
        let skins_ru = vec![named(103001, "K/DA ALL OUT Ари")];
        let skins = build(champs_en, skins_en, champs_ru, skins_ru);

        assert_eq!(skins.iter().map(|s| s.id).collect::<Vec<_>>(), [103000, 103001]);

        let kda = skins.iter().find(|s| s.id == 103001).unwrap();
        // Показываем по-русски.
        assert_eq!(kda.title, "K/DA ALL OUT Ари");
        assert_eq!(kda.champion, "Ари");
        assert!(kda.splash_url.as_deref().unwrap().ends_with("/default/assets/x.jpg"));
        // Ищем и по-английски, и по-русски, и по id.
        assert!(kda.matches("ahri"));
        assert!(kda.matches("ари"));
        assert!(kda.matches("k/da"));
        assert!(kda.matches("103001"));
        assert!(!kda.matches("garen"));
        // Пустой запрос — весь каталог.
        assert!(kda.matches("   "));
    }

    #[test]
    fn parses_both_array_and_object() {
        let arr: Listing = serde_json::from_str(r#"[{"id":1,"name":"A"}]"#).unwrap();
        let obj: Listing = serde_json::from_str(r#"{"1":{"id":1,"name":"A","splashPath":"/x.jpg"}}"#).unwrap();
        assert_eq!(arr.into_vec().len(), 1);
        assert_eq!(obj.into_vec()[0].splash_path.as_deref(), Some("/x.jpg"));
    }

    /// Старшие ступени «легендарных» образов: свои id, названия и арты.
    #[test]
    fn stages_of_a_skin_are_separate_skins() {
        let json = |first: &str, second: &str| {
            let text = format!(
                r#"{{"103085": {{"id": 103085, "name": "{first}", "splashPath": "/lol-game-data/assets/A85.jpg",
                    "questSkinInfo": {{"name": "Hall of Legends", "tiers": [
                        {{"id": 103085, "name": "{first}", "stage": 1, "splashPath": "/lol-game-data/assets/A85.jpg"}},
                        {{"id": 103086, "name": "{second}", "stage": 2, "splashPath": "/lol-game-data/assets/A86.jpg"}}
                    ]}}}},
                    "103000": {{"id": 103000, "name": "{first}", "questSkinInfo": null}}}}"#
            );
            serde_json::from_str::<Listing>(&text).unwrap().into_vec()
        };
        let skins = build(
            vec![named(103, "Ahri")],
            json("Risen Legend Ahri", "Immortalized Legend Ahri"),
            vec![named(103, "Ари")],
            json("Великая легенда Ари", "Бессмертная легенда Ари"),
        );
        assert_eq!(skins.iter().map(|s| s.id).collect::<Vec<_>>(), [103000, 103085, 103086]);
        let top = &skins[2];
        assert_eq!((top.title.as_str(), top.champion.as_str()), ("Бессмертная легенда Ари", "Ари"));
        assert!(top.splash_url.as_deref().is_some_and(|url| url.ends_with("/a86.jpg")));
        assert!(top.matches("immortalized"));
    }
}
