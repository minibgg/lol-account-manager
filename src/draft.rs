//! Автобан и клавиши заклинаний в выборе чемпионов (вкладка «Лобби»).
//!
//! [`DraftSettings`] — что выбрал игрок: кого банить на каждой роли и какое заклинание на какой
//! клавише держать. [`Draft`] помнит идущий выбор чемпионов и на каждом опросе клиента решает,
//! что сделать прямо сейчас (см. [`Draft::step`]). Ни сети, ни часов здесь нет, поэтому всё
//! проверяется тестами; запросы клиенту шлёт `Worker::watch_draft` в backend.rs.
//!
//! Главное правило автобана: последнее слово — за человеком. Чемпион сначала появляется в
//! клиенте на месте бана, а подтверждается не сразу (см. [`BanMoment`]). Если за это время
//! выбрали другого или нажали «отменить», программа не вмешивается.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::clash::{self, CLASH_QUEUES};
use crate::lcu::models::{LcuDraft, LcuDraftMember};
use crate::lobby::Position;
use crate::riot::models::is_arena;

/// Больше чемпионов в один список не записать: до шестого дело всё равно не дойдёт.
pub const MAX_BANS: usize = 5;

/// «Через 5 с»: столько чемпион стоит в клиенте, прежде чем программа его подтвердит.
/// «Под конец»: за столько до конца банов она это сделает.
const BAN_PAUSE: Duration = Duration::from_secs(5);
/// Подтверждаем не позже чем за столько до конца: запрос и ответ тоже занимают время.
const LAST_MOMENT: Duration = Duration::from_secs(2);
/// Через сколько после запроса искать его итог в ответе клиента: раньше там бывает старое.
pub const SETTLE: Duration = Duration::from_millis(700);
/// После стольких отказов подряд считаем, что клиент это не примет.
const MAX_REFUSALS: u32 = 3;
/// Сколько раз за один выбор чемпионов возвращаем заклинания на места. Если их упорно меняет
/// другая программа, спорить с ней без конца не будем.
const MAX_SWAPS: u32 = 10;

// ---------------------------------------------------------------------------
// Настройки
// ---------------------------------------------------------------------------

/// Чемпион для списка «кого банить». Имена — строчными, как всё в окне.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Champion {
    pub id: i32,
    /// «дрейвен».
    pub name: String,
    /// «draven»: искать можно и по-английски.
    pub english: String,
}

/// Чей это список банов.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BanSlot {
    /// Общий: для ролей без своего списка и запасной для остальных.
    Any,
    Role(Position),
}

impl BanSlot {
    /// В том порядке, в каком они стоят в настройке.
    pub const ALL: [Self; 6] = [
        Self::Any,
        Self::Role(Position::Top),
        Self::Role(Position::Jungle),
        Self::Role(Position::Middle),
        Self::Role(Position::Bottom),
        Self::Role(Position::Utility),
    ];
}

/// Кого банить на одной роли.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BanList {
    /// Номера чемпионов. Банится первый свободный слева.
    pub champions: Vec<i32>,
    /// «На этой роли без автобана». У общего списка не бывает.
    pub by_hand: bool,
}

impl BanList {
    /// Дописать чемпиона в конец. Выбрали, кого банить, — значит, автобан здесь нужен.
    pub fn add(&mut self, id: i32) {
        if self.champions.len() < MAX_BANS && !self.champions.contains(&id) {
            self.champions.push(id);
            self.by_hand = false;
        }
    }
}

/// Когда подтверждать бан.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BanMoment {
    AtOnce,
    #[default]
    AfterPause,
    AtEnd,
}

/// Как автобан относится к очереди.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueBans {
    On,
    /// Выключен галочкой «в играх».
    Off,
    /// Банов в этом режиме нет — или режим особый, и автобан за него не берётся.
    Unknown,
}

/// Настройка автобана.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoBan {
    pub enabled: bool,
    pub any: BanList,
    pub top: BanList,
    pub jungle: BanList,
    pub middle: BanList,
    pub bottom: BanList,
    pub utility: BanList,
    pub moment: BanMoment,
    // В каких играх банить.
    pub ranked: bool,
    pub normal: bool,
    pub arena: bool,
    pub clash: bool,
}

impl Default for AutoBan {
    fn default() -> Self {
        let empty = BanList::default;
        Self {
            enabled: false,
            any: empty(),
            top: empty(),
            jungle: empty(),
            middle: empty(),
            bottom: empty(),
            utility: empty(),
            moment: BanMoment::default(),
            ranked: true,
            normal: true,
            // На Арене ролей нет, а в Clash о банах договаривается команда.
            arena: false,
            clash: false,
        }
    }
}

impl AutoBan {
    pub fn list(&self, slot: BanSlot) -> &BanList {
        match slot {
            BanSlot::Any => &self.any,
            BanSlot::Role(Position::Top) => &self.top,
            BanSlot::Role(Position::Jungle) => &self.jungle,
            BanSlot::Role(Position::Middle) => &self.middle,
            BanSlot::Role(Position::Bottom) => &self.bottom,
            BanSlot::Role(Position::Utility) => &self.utility,
        }
    }

    pub fn list_mut(&mut self, slot: BanSlot) -> &mut BanList {
        match slot {
            BanSlot::Any => &mut self.any,
            BanSlot::Role(Position::Top) => &mut self.top,
            BanSlot::Role(Position::Jungle) => &mut self.jungle,
            BanSlot::Role(Position::Middle) => &mut self.middle,
            BanSlot::Role(Position::Bottom) => &mut self.bottom,
            BanSlot::Role(Position::Utility) => &mut self.utility,
        }
    }

    /// Не выбран ни один чемпион.
    pub fn is_empty(&self) -> bool {
        BanSlot::ALL.into_iter().all(|slot| self.list(slot).champions.is_empty())
    }

    /// Кого банить на этой роли, по порядку: сначала её список, за ним общий. Роли может и не
    /// быть (Арена) — тогда только общий.
    pub fn order(&self, position: Option<Position>) -> Vec<i32> {
        let own = position.map(|p| self.list(BanSlot::Role(p)).champions.as_slice()).unwrap_or_default();
        let mut order = Vec::new();
        for id in own.iter().chain(&self.any.champions) {
            if !order.contains(id) {
                order.push(*id);
            }
        }
        order
    }

    /// Банить ли в играх этой очереди.
    pub fn in_queue(&self, queue_id: i32) -> QueueBans {
        let wanted = match queue_id {
            420 | 440 | 710 => self.ranked,
            400 => self.normal,
            id if CLASH_QUEUES.contains(&id) => self.clash,
            id if is_arena(id) => self.arena,
            _ => return QueueBans::Unknown,
        };
        if wanted { QueueBans::On } else { QueueBans::Off }
    }
}

/// Клавиша заклинания.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SpellKey {
    D,
    F,
}

impl SpellKey {
    pub fn label(self) -> &'static str {
        match self {
            Self::D => "D",
            Self::F => "F",
        }
    }
}

/// Правило: «скачок на D».
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpellRule {
    /// Номер заклинания в обычных режимах (см. [`SPELLS`]).
    pub spell: u64,
    pub key: SpellKey,
}

/// Настройка клавиш заклинаний.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpellKeys {
    pub enabled: bool,
    /// Главнее правило, которое выше.
    pub rules: Vec<SpellRule>,
}

impl Default for SpellKeys {
    fn default() -> Self {
        Self {
            enabled: false,
            rules: vec![
                SpellRule { spell: FLASH, key: SpellKey::D },
                SpellRule { spell: SMITE, key: SpellKey::F },
            ],
        }
    }
}

const FLASH: u64 = 4;
const SMITE: u64 = 11;

/// Заклинания, которым можно назначить клавишу: номер, название и номера того же заклинания в
/// особых режимах (на Арене скачок — 2202, в режиме Jade у всех свои номера).
pub const SPELLS: [(u64, &str, &[u64]); 10] = [
    (FLASH, "скачок", &[74, 2202]),
    (SMITE, "кара", &[711]),
    (12, "телепорт", &[712]),
    (14, "воспламенение", &[714]),
    (7, "исцеление", &[77]),
    (21, "барьер", &[721]),
    (3, "изнурение", &[73]),
    (1, "очищение", &[71]),
    (6, "призрак", &[76]),
    (32, "метка", &[39]),
];

/// Номер заклинания в обычных режимах: по нему записаны правила.
fn usual_spell(id: u64) -> u64 {
    SPELLS.iter().find(|(_, _, same)| same.contains(&id)).map_or(id, |(usual, _, _)| *usual)
}

/// «скачок»; незнакомое заклинание — «другое».
pub fn spell_name(id: u64) -> &'static str {
    let usual = usual_spell(id);
    match SPELLS.iter().find(|(spell, _, _)| *spell == usual) {
        Some((_, name, _)) => name,
        None => match id {
            13 | 713 => "ясность",
            2201 => "бегство",
            _ => "другое",
        },
    }
}

impl SpellKeys {
    /// Надо ли поменять местами заклинания, стоящие на D и на F. Решает первое подходящее
    /// правило; `None` — ни одно не подошло.
    fn needs_swap(&self, d: u64, f: u64) -> Option<bool> {
        let (d, f) = (usual_spell(d), usual_spell(f));
        self.rules.iter().find_map(|rule| {
            if rule.spell == d {
                Some(rule.key == SpellKey::F)
            } else if rule.spell == f {
                Some(rule.key == SpellKey::D)
            } else {
                None
            }
        })
    }
}

/// Всё, что настраивается для выбора чемпионов. Хранится в базе этого компьютера, к аккаунту не
/// привязано: кто бы ни играл на аккаунте до вас, у вас клавиши свои.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DraftSettings {
    pub ban: AutoBan,
    pub spells: SpellKeys,
}

impl DraftSettings {
    /// Есть ли программе что делать в выборе чемпионов.
    pub fn is_on(&self) -> bool {
        self.ban.enabled || self.spells.enabled
    }

    /// Запись из базы. Её нет или она испорчена — всё выключено.
    pub fn from_json(json: Option<&str>) -> Self {
        json.and_then(|json| serde_json::from_str(json).ok()).unwrap_or_default()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("структура из чисел и строк всегда записывается в JSON")
    }
}

// ---------------------------------------------------------------------------
// Что происходит — для окна
// ---------------------------------------------------------------------------

/// Почему чемпиона из списка забанить нельзя.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    Banned,
    /// Союзник взял его или показывает, что хочет взять.
    Ally,
    /// Вы сами показываете, что хотите его взять.
    Mine,
    Enemy,
    /// Клиент его банить не даёт.
    Refused,
}

/// Как дела у автобана в этом выборе чемпионов.
#[derive(Debug, Clone, PartialEq)]
pub enum BanStatus {
    /// Ваш бан ещё впереди.
    Ahead { champion: i32, instead_of: Option<(i32, Taken)> },
    /// Чемпион стоит в клиенте, в `until` программа его подтвердит.
    Waiting { champion: i32, instead_of: Option<(i32, Taken)>, from: Instant, until: Instant },
    /// Бан сделан — программой или вами. `None` — никого не забанили.
    Done { champion: Option<i32>, instead_of: Option<(i32, Taken)> },
    /// В клиенте выбран другой чемпион: решаете вы. `None` — выбрано «никого не банить».
    Yours(Option<i32>),
    AllTaken,
    /// Клиент раз за разом не принимает бан.
    Refused,
    /// Для этой роли никто не выбран.
    NoList(Option<Position>),
    /// На этой роли — без автобана.
    RoleOff(Position),
    /// Нажали «отменить» или «без автобана».
    Skipped,
    QueueOff,
    /// Банов в этом режиме нет, или автобан за него не берётся.
    NoBans,
}

/// Что с заклинаниями.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpellNote {
    /// Стоят наоборот: программа меняет их местами.
    Reversed,
    Swapped,
    InPlace,
    NoRule,
    /// Клиент не дал поменять, или их каждый раз возвращает кто-то ещё.
    Refused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpellStatus {
    pub d: u64,
    pub f: u64,
    pub note: SpellNote,
}

/// Что происходит в выборе чемпионов. `None` — функция выключена или выбор ещё не начался.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DraftState {
    pub ban: Option<BanStatus>,
    pub spells: Option<SpellStatus>,
}

// ---------------------------------------------------------------------------
// Решения
// ---------------------------------------------------------------------------

/// Что попросить у клиента.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Поставить чемпиона на место бана (`confirm` — и сразу подтвердить).
    Ban { action_id: i64, champion_id: i32, confirm: bool },
    /// Заклинания на клавишах D и F.
    Spells { d: u64, f: u64 },
}

/// Решение на этом опросе.
#[derive(Debug, Default)]
pub struct Step {
    pub state: DraftState,
    pub requests: Vec<Request>,
    /// Когда посмотреть снова, если это раньше обычного опроса. А если были запросы — через
    /// [`SETTLE`] после ответа на них.
    pub wake: Option<Instant>,
}

impl Step {
    fn wake_at(&mut self, at: Instant) {
        self.wake = Some(self.wake.map_or(at, |wake| wake.min(at)));
    }
}

/// Что известно на этом опросе, кроме самого ответа клиента.
#[derive(Debug, Clone, Copy)]
pub struct Tick {
    /// Нажали «отменить»: до конца этого выбора чемпионов не баним.
    pub skipped: bool,
    pub now: Instant,
    /// Это же время по часам компьютера, мс: по ним клиент ведёт свой таймер.
    pub unix_ms: f64,
}

/// Идущий выбор чемпионов: что программа уже сделала и чего ждёт.
#[derive(Debug, Default)]
pub struct Draft {
    turn: Option<Turn>,
    /// Номер вашего бана. После банов с союзником меняются местами, и по месту его уже не найти:
    /// там числится чужой.
    own_ban: Option<i64>,
    /// Пара заклинаний (по возрастанию номеров) и отказы клиента, пока стоит она.
    pair: [u64; 2],
    spell_refusals: u32,
    /// Запрос принят, но итога ещё не видно.
    spells_asked: Option<Instant>,
    swaps: u32,
    /// Пара, которую программа поставила на места.
    swapped: Option<[u64; 2]>,
}

/// Ваш бан: от начала хода до следующего выбора чемпионов.
#[derive(Debug)]
struct Turn {
    action_id: i64,
    champion: i32,
    instead_of: Option<(i32, Taken)>,
    /// С какого момента отсчитываем паузу.
    from: Instant,
    /// Кого программа поставила на место бана. Если там кто-то другой, его выбрал человек.
    placed: Option<i32>,
    /// Последний принятый запрос: когда и было ли в нём подтверждение. Итога ещё не видно.
    asked: Option<(Instant, bool)>,
    /// Отказы клиента: чемпион и сколько раз.
    refusals: Vec<(i32, u32)>,
    /// Человек вмешался («отменить» или другой чемпион). Продолжим — пауза начнётся заново.
    interrupted: bool,
}

impl Turn {
    fn new(action_id: i64, champion: i32, now: Instant) -> Self {
        Self {
            action_id,
            champion,
            instead_of: None,
            from: now,
            placed: None,
            asked: None,
            refusals: Vec::new(),
            interrupted: false,
        }
    }

    fn refuse(&mut self, champion: i32) {
        match self.refusals.iter_mut().find(|(id, _)| *id == champion) {
            Some((_, times)) => *times += 1,
            None => self.refusals.push((champion, 1)),
        }
    }

    fn refused(&self, champion: i32) -> bool {
        self.refusals.iter().any(|(id, times)| *id == champion && *times >= MAX_REFUSALS)
    }

    /// Итог последнего запроса уже должен быть виден. Чемпион не появился или бан так и не
    /// подтвердился — клиент, хоть и ответил «хорошо», ничего не сделал.
    fn settle(&mut self, standing: i32, now: Instant) {
        if let Some((_, confirm)) = self.asked.take_if(|(at, _)| now >= *at + SETTLE)
            && let Some(placed) = self.placed
            && (confirm || standing == 0)
        {
            self.refuse(placed);
        }
    }
}

impl Draft {
    /// Что происходит и что сделать прямо сейчас. Вызывается на каждом опросе клиента, пока идёт
    /// выбор чемпионов. Как клиент ответил на запросы, сообщают в [`Self::answered`].
    pub fn step(&mut self, settings: &DraftSettings, draft: &LcuDraft, tick: Tick) -> Step {
        let mut step = Step::default();
        if settings.ban.enabled {
            step.state.ban = Some(self.ban(&settings.ban, draft, tick, &mut step));
        } else {
            self.turn = None;
        }
        if settings.spells.enabled {
            step.state.spells = self.spells(&settings.spells, draft, tick, &mut step);
        }
        step
    }

    /// Клиент ответил на запрос. `accepted` — он его принял; сделал ли — покажет следующий опрос.
    pub fn answered(&mut self, request: Request, accepted: bool, now: Instant) {
        match request {
            Request::Ban { action_id, champion_id, confirm } => {
                let Some(turn) = self.turn.as_mut().filter(|turn| turn.action_id == action_id) else { return };
                if accepted {
                    turn.placed = Some(champion_id);
                    turn.asked = Some((now, confirm));
                } else {
                    turn.refuse(champion_id);
                }
            }
            Request::Spells { .. } if accepted => {
                self.swaps += 1;
                self.swapped = Some(self.pair);
                self.spells_asked = Some(now);
            }
            Request::Spells { .. } => self.spell_refusals += 1,
        }
    }

    fn ban(&mut self, rules: &AutoBan, draft: &LcuDraft, tick: Tick, step: &mut Step) -> BanStatus {
        match rules.in_queue(draft.queue_id.unwrap_or(0)) {
            QueueBans::On => {}
            QueueBans::Off => return BanStatus::QueueOff,
            QueueBans::Unknown => return BanStatus::NoBans,
        }
        let bans = || draft.own_actions().filter(|a| a.kind == "ban");
        let action = bans().find(|a| !a.completed && (a.is_in_progress || !draft.is_past(a.id)));
        if let Some(action) = action {
            self.own_ban = Some(action.id);
        }
        let known = self.own_ban.and_then(|id| draft.actions.iter().flatten().find(|a| a.id == id));
        match (action, known.or_else(|| bans().last())) {
            (None, Some(last)) => {
                let ours = self.turn.as_ref().filter(|t| t.action_id == last.id && t.champion == last.champion_id);
                return BanStatus::Done {
                    champion: (last.completed && last.champion_id > 0).then_some(last.champion_id),
                    instead_of: ours.and_then(|turn| turn.instead_of),
                };
            }
            // Ходы уже известны, а вашего бана среди них нет.
            (None, None) if draft.actions.iter().any(|group| !group.is_empty()) => return BanStatus::NoBans,
            _ => {}
        }

        let position = draft.me().and_then(|me| clash::position(&me.assigned_position));
        if let Some(role) = position.filter(|role| rules.list(BanSlot::Role(*role)).by_hand) {
            return BanStatus::RoleOff(role);
        }
        let order = rules.order(position);
        if order.is_empty() {
            return BanStatus::NoList(position);
        }

        let standing = action.map_or(0, |a| a.champion_id);
        self.turn = self.turn.take().filter(|turn| action.is_some_and(|a| a.id == turn.action_id));
        if let Some(turn) = &mut self.turn {
            turn.settle(standing, tick.now);
        }
        let mut instead_of = None;
        let mut free = None;
        for id in &order {
            match self.why_taken(*id, standing, draft) {
                None => {
                    free = Some(*id);
                    break;
                }
                Some(why) => {
                    instead_of.get_or_insert((*id, why));
                }
            }
        }
        let Some(champion) = free else {
            let refused = self.turn.as_ref().is_some_and(|turn| order.iter().any(|id| turn.refused(*id)));
            return if refused { BanStatus::Refused } else { BanStatus::AllTaken };
        };
        if tick.skipped {
            if let Some(turn) = &mut self.turn {
                turn.interrupted = true;
            }
            return BanStatus::Skipped;
        }
        // Пока игроки показывают, кого хотят взять (PLANNING), банить ещё нельзя.
        let Some(action) = action.filter(|a| a.is_in_progress && draft.timer.phase != "PLANNING") else {
            return BanStatus::Ahead { champion, instead_of };
        };

        let now = tick.now;
        let turn = self.turn.get_or_insert_with(|| Turn::new(action.id, champion, now));
        // Пока итог нашего запроса не виден, в клиенте может стоять старое — не судим по нему.
        if turn.asked.is_none() && standing != 0 && standing != champion && turn.placed != Some(standing) {
            turn.interrupted = true;
            return BanStatus::Yours((standing > 0).then_some(standing));
        }
        if standing == champion {
            turn.placed = Some(champion); // выбрал сам человек — всё равно что мы
        }
        // У человека всегда есть вся пауза, чтобы передумать.
        if turn.interrupted || turn.champion != champion {
            turn.from = now;
        }
        turn.interrupted = false;
        turn.champion = champion;
        turn.instead_of = instead_of;

        let from = turn.from;
        let until = confirm_at(rules.moment, from, now, draft.timer.left(tick.unix_ms));
        if let Some((at, _)) = turn.asked {
            step.wake_at(at + SETTLE);
        } else if now >= until || standing != champion {
            step.requests.push(Request::Ban { action_id: action.id, champion_id: champion, confirm: now >= until });
        } else {
            step.wake_at(until);
        }
        BanStatus::Waiting { champion, instead_of, from, until }
    }

    /// Почему этого чемпиона не забанить; `None` — можно. `standing` — кто сейчас стоит в клиенте
    /// на месте вашего бана.
    ///
    /// Список `bannable-champion-ids` у клиента не спрашиваем: в начале банов нужных чемпионов в
    /// нём может не быть, и автобан стоял, пока человек сам не щёлкнет по чемпиону (0.6.16–0.6.18).
    /// Кого банить и правда нельзя, видно по отказам на сам запрос.
    fn why_taken(&self, id: i32, standing: i32, draft: &LcuDraft) -> Option<Taken> {
        let me = draft.local_player_cell_id;
        let wants = |m: &LcuDraftMember| m.champion_id == id || m.champion_pick_intent == id;
        let banned = draft.actions.iter().flatten().any(|a| a.kind == "ban" && a.completed && a.champion_id == id)
            || draft.bans.my_team_bans.contains(&id)
            || draft.bans.their_team_bans.contains(&id);
        if banned {
            Some(Taken::Banned)
        } else if draft.my_team.iter().any(|m| m.cell_id != me && wants(m)) {
            Some(Taken::Ally)
        } else if draft.their_team.iter().any(|m| m.champion_id == id) {
            Some(Taken::Enemy)
        } else if self.turn.as_ref().is_some_and(|turn| turn.refused(id)) {
            Some(Taken::Refused)
        } else if id == standing {
            None
        } else if draft.me().is_some_and(wants) {
            Some(Taken::Mine)
        } else {
            None
        }
    }

    fn spells(&mut self, keys: &SpellKeys, draft: &LcuDraft, tick: Tick, step: &mut Step) -> Option<SpellStatus> {
        let me = draft.me()?;
        let (d, f) = (me.spell1_id, me.spell2_id);
        if d == 0 || f == 0 {
            return None; // клиент их ещё не назвал
        }
        let pair = [d.min(f), d.max(f)];
        if pair != self.pair {
            self.pair = pair;
            self.spell_refusals = 0;
            self.spells_asked = None;
        }
        let note = match keys.needs_swap(d, f) {
            None => SpellNote::NoRule,
            Some(false) => {
                self.spell_refusals = 0;
                self.spells_asked = None;
                if self.swapped == Some(pair) { SpellNote::Swapped } else { SpellNote::InPlace }
            }
            Some(true) => {
                // Клиент ответил «хорошо», а заклинания остались как были.
                if self.spells_asked.take_if(|at| tick.now >= *at + SETTLE).is_some() {
                    self.spell_refusals += 1;
                }
                if self.spell_refusals >= MAX_REFUSALS || self.swaps >= MAX_SWAPS {
                    SpellNote::Refused
                } else {
                    if let Some(at) = self.spells_asked {
                        step.wake_at(at + SETTLE);
                    } else if draft.timer.phase != "GAME_STARTING" {
                        step.requests.push(Request::Spells { d: f, f: d });
                    }
                    SpellNote::Reversed
                }
            }
        };
        Some(SpellStatus { d, f, note })
    }
}

/// Когда подтвердить бан, если отсчёт идёт с момента `from`. `left` — сколько осталось до конца
/// банов (`None` — время не ограничено).
fn confirm_at(moment: BanMoment, from: Instant, now: Instant, left: Option<Duration>) -> Instant {
    // Момент за `time` до конца; если он уже прошёл — сейчас.
    let before_end = |time: Duration| left.map(|left| now + left.saturating_sub(time));
    let wanted = match moment {
        BanMoment::AtOnce => from,
        BanMoment::AfterPause => from + BAN_PAUSE,
        BanMoment::AtEnd => before_end(BAN_PAUSE).unwrap_or(from + BAN_PAUSE),
    };
    before_end(LAST_MOMENT).map_or(wanted, |last| wanted.min(last))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lcu::models::{LcuDraftAction, LcuDraftTimer};

    const DRAVEN: i32 = 119;
    const SAMIRA: i32 = 360;
    const YUUMI: i32 = 350;
    const ZED: i32 = 238;
    /// Ваше место за столом и номер вашего бана.
    const ME: i64 = 3;
    /// Начало этапа банов по часам компьютера, мс.
    const EPOCH: f64 = 1_798_000_000_000.0;

    /// Клиент League понарошку. Время идёт по команде теста, запросы исполняются сразу.
    struct Client {
        draft: LcuDraft,
        settings: DraftSettings,
        skipped: bool,
        /// На этих чемпионов отвечает отказом.
        refuses: Vec<i32>,
        /// Отвечает «хорошо», но ничего не делает.
        deaf: bool,
        brain: Draft,
        state: DraftState,
        /// Что и когда (мс) у него просили.
        log: Vec<(u64, Request)>,
        start: Instant,
        next_poll: u64,
    }

    impl Client {
        /// Ранговая: вы — бот, баны только что начались и идут 30 секунд, банят все сразу.
        fn ranked() -> Self {
            let member = |cell_id, role: &str| LcuDraftMember { cell_id, assigned_position: role.into(), ..Default::default() };
            let action = |id, actor_cell_id, kind: &str| LcuDraftAction { id, actor_cell_id, kind: kind.into(), ..Default::default() };
            let bans = (0..10).map(|cell| LcuDraftAction { is_in_progress: true, ..action(cell, cell, "ban") }).collect();
            let mut settings = DraftSettings::default();
            settings.ban.enabled = true;
            settings.ban.bottom.champions = vec![DRAVEN, SAMIRA];
            settings.ban.any.champions = vec![YUUMI];
            Self {
                draft: LcuDraft {
                    queue_id: Some(420),
                    local_player_cell_id: ME,
                    my_team: ["top", "jungle", "middle", "bottom", "utility"].into_iter().zip(0..).map(|(role, cell)| member(cell, role)).collect(),
                    their_team: (5..10).map(|cell| member(cell, "")).collect(),
                    actions: vec![
                        bans,
                        vec![action(100, -1, "ten_bans_reveal")],
                        (0..10).map(|cell| action(10 + cell, cell, "pick")).collect(),
                    ],
                    timer: LcuDraftTimer {
                        phase: "BAN_PICK".into(),
                        adjusted_time_left_in_phase: 30_000.0,
                        total_time_in_phase: 30_000.0,
                        internal_now_in_epoch_ms: EPOCH,
                        is_infinite: false,
                    },
                    ..Default::default()
                },
                settings,
                skipped: false,
                refuses: Vec::new(),
                deaf: false,
                brain: Draft::default(),
                state: DraftState::default(),
                log: Vec::new(),
                start: Instant::now(),
                next_poll: 0,
            }
        }

        fn at(&self, ms: u64) -> Instant {
            self.start + Duration::from_millis(ms)
        }

        /// Опрашивать клиент до этого момента так же, как `Worker::watch_draft`.
        fn run(&mut self, until_ms: u64) -> BanStatus {
            while self.next_poll <= until_ms {
                let (ms, now) = (self.next_poll, self.at(self.next_poll));
                let tick = Tick { skipped: self.skipped, now, unix_ms: EPOCH + ms as f64 };
                let step = self.brain.step(&self.settings, &self.draft, tick);
                self.state = step.state;
                self.next_poll = ms + 1000;
                if let Some(wake) = step.wake {
                    assert!(wake > now, "просыпаться надо позже, иначе опрос пойдёт без остановки");
                    self.next_poll = self.next_poll.min((wake - self.start).as_millis() as u64);
                }
                for request in step.requests {
                    self.log.push((ms, request));
                    let accepted = self.obey(request);
                    self.brain.answered(request, accepted, now);
                    self.next_poll = ms + SETTLE.as_millis() as u64;
                }
            }
            self.state.ban.clone().expect("автобан включён")
        }

        fn obey(&mut self, request: Request) -> bool {
            match request {
                Request::Ban { champion_id, .. } if self.refuses.contains(&champion_id) => return false,
                _ if self.deaf => {}
                Request::Ban { action_id, champion_id, confirm } => {
                    let action = self.draft.actions.iter_mut().flatten().find(|a| a.id == action_id).unwrap();
                    assert!(action.is_in_progress && !action.completed && action.actor_cell_id == ME, "не ваш ход");
                    action.champion_id = champion_id;
                    action.completed = confirm;
                }
                Request::Spells { d, f } => (self.me().spell1_id, self.me().spell2_id) = (d, f),
            }
            true
        }

        fn me(&mut self) -> &mut LcuDraftMember {
            &mut self.draft.my_team[ME as usize]
        }

        fn my_ban(&mut self) -> &mut LcuDraftAction {
            &mut self.draft.actions[0][ME as usize]
        }

        /// Запросы про баны: когда, кого и подтверждали ли.
        fn bans(&self) -> Vec<(u64, i32, bool)> {
            let ban = |&(ms, request): &(u64, Request)| match request {
                Request::Ban { champion_id, confirm, .. } => Some((ms, champion_id, confirm)),
                Request::Spells { .. } => None,
            };
            self.log.iter().filter_map(ban).collect()
        }
    }

    // ----- Автобан ------------------------------------------------------------------

    #[test]
    fn shows_the_champion_then_confirms_after_a_pause() {
        let mut client = Client::ranked();
        let (from, until) = (client.at(0), client.at(5_000));
        let waiting = BanStatus::Waiting { champion: DRAVEN, instead_of: None, from, until };
        assert_eq!(client.run(4_900), waiting);
        assert_eq!(client.bans(), [(0, DRAVEN, false)], "пока только показан в клиенте");
        assert_eq!(client.run(6_000), BanStatus::Done { champion: Some(DRAVEN), instead_of: None });
        client.run(29_000);
        assert_eq!(client.bans(), [(0, DRAVEN, false), (5_000, DRAVEN, true)], "и больше ничего не просим");
    }

    #[test]
    fn the_moment_of_the_ban_is_up_to_the_player() {
        use BanMoment::{AfterPause, AtEnd, AtOnce};
        /// Когда (мс) просили клиент и просили ли подтвердить.
        type Asked = &'static [(u64, bool)];
        let cases: [(BanMoment, f64, Asked); 7] = [
            (AtOnce, 30_000.0, &[(0, true)]),
            (AfterPause, 30_000.0, &[(0, false), (5_000, true)]),
            (AtEnd, 30_000.0, &[(0, false), (25_000, true)]),
            // Зашли в выбор под самый конец — подтверждаем за 2 секунды до него.
            (AfterPause, 4_000.0, &[(0, false), (2_000, true)]),
            (AfterPause, 1_500.0, &[(0, true)]),
            (AtEnd, 4_000.0, &[(0, true)]),
            // Сколько осталось, клиент не сказал, — обычная пауза.
            (AtEnd, 0.0, &[(0, false), (5_000, true)]),
        ];
        for (moment, left, expected) in cases {
            let mut client = Client::ranked();
            client.settings.ban.moment = moment;
            client.draft.timer.adjusted_time_left_in_phase = left;
            client.draft.timer.total_time_in_phase = left;
            client.run(29_000);
            let got: Vec<_> = client.bans().into_iter().map(|(ms, _, confirm)| (ms, confirm)).collect();
            assert_eq!(got, expected, "{moment:?}, осталось {left} мс");
        }
    }

    /// Часы клиента и компьютера разошлись — паузу это отнять не должно.
    #[test]
    fn wrong_clock_does_not_cut_the_pause() {
        for clock in [0.0, EPOCH - 3_600_000.0, EPOCH + 3_600_000.0] {
            let mut client = Client::ranked();
            client.draft.timer.internal_now_in_epoch_ms = clock;
            client.run(10_000);
            assert_eq!(client.bans(), [(0, DRAVEN, false), (5_000, DRAVEN, true)], "часы клиента: {clock}");
        }
    }

    #[test]
    fn waits_for_its_turn() {
        // Игроки ещё показывают, кого хотят взять.
        let mut client = Client::ranked();
        client.draft.timer.phase = "PLANNING".into();
        assert_eq!(client.run(10_000), BanStatus::Ahead { champion: DRAVEN, instead_of: None });
        client.draft.timer.phase = "BAN_PICK".into();
        client.run(12_000);
        assert_eq!(client.bans(), [(11_000, DRAVEN, false)]);

        // Clash: банят по очереди.
        let mut client = Client::ranked();
        client.draft.queue_id = Some(700);
        client.settings.ban.clash = true;
        client.my_ban().is_in_progress = false;
        assert_eq!(client.run(10_000), BanStatus::Ahead { champion: DRAVEN, instead_of: None });
        client.my_ban().is_in_progress = true;
        client.run(12_000);
        assert_eq!(client.bans(), [(11_000, DRAVEN, false)]);
    }

    #[test]
    fn moves_on_when_an_ally_takes_the_champion() {
        let mut client = Client::ranked();
        client.run(3_000);
        client.draft.my_team[0].champion_pick_intent = DRAVEN;
        let instead_of = Some((DRAVEN, Taken::Ally));
        let (from, until) = (client.at(3_700), client.at(8_700));
        assert_eq!(client.run(4_000), BanStatus::Waiting { champion: SAMIRA, instead_of, from, until });
        assert_eq!(client.run(9_500), BanStatus::Done { champion: Some(SAMIRA), instead_of });
        let expected = [(0, DRAVEN, false), (3_700, SAMIRA, false), (8_700, SAMIRA, true)];
        assert_eq!(client.bans(), expected, "у нового чемпиона своя пауза");

        // Союзник передумал — возвращаемся к первому.
        let mut client = Client::ranked();
        client.draft.my_team[0].champion_id = DRAVEN;
        client.run(2_000);
        client.draft.my_team[0].champion_id = 0;
        client.run(20_000);
        assert_eq!(client.bans(), [(0, SAMIRA, false), (2_700, DRAVEN, false), (7_700, DRAVEN, true)]);
    }

    #[test]
    fn skips_champions_that_cannot_be_banned() {
        type Setup = fn(&mut Client);
        let cases: [(Taken, Setup); 7] = [
            (Taken::Banned, |c| (c.draft.actions[0][7].champion_id, c.draft.actions[0][7].completed) = (DRAVEN, true)),
            (Taken::Banned, |c| c.draft.bans.my_team_bans = vec![0, DRAVEN]),
            (Taken::Banned, |c| c.draft.bans.their_team_bans = vec![DRAVEN]),
            (Taken::Ally, |c| c.draft.my_team[4].champion_id = DRAVEN),
            (Taken::Ally, |c| c.draft.my_team[4].champion_pick_intent = DRAVEN),
            (Taken::Mine, |c| c.me().champion_pick_intent = DRAVEN),
            (Taken::Enemy, |c| c.draft.their_team[0].champion_id = DRAVEN),
        ];
        for (why, setup) in cases {
            let mut client = Client::ranked();
            setup(&mut client);
            let done = BanStatus::Done { champion: Some(SAMIRA), instead_of: Some((DRAVEN, why)) };
            assert_eq!(client.run(6_000), done);
            assert_eq!(client.bans(), [(0, SAMIRA, false), (5_000, SAMIRA, true)], "{why:?}");
        }
        // Соперник только показал чемпиона на бан, но не подтвердил: он ещё свободен.
        let mut client = Client::ranked();
        client.draft.actions[0][7].champion_id = DRAVEN;
        client.run(100);
        assert_eq!(client.bans(), [(0, DRAVEN, false)]);
    }

    #[test]
    fn says_when_everyone_is_taken() {
        let mut client = Client::ranked();
        client.draft.bans.their_team_bans = vec![DRAVEN, SAMIRA, YUUMI];
        assert_eq!(client.run(29_000), BanStatus::AllTaken);
        assert_eq!(client.bans(), []);
    }

    #[test]
    fn never_overrules_the_player() {
        let mut client = Client::ranked();
        client.run(2_000);
        client.my_ban().champion_id = ZED;
        assert_eq!(client.run(12_000), BanStatus::Yours(Some(ZED)));
        client.my_ban().champion_id = -1;
        assert_eq!(client.run(14_000), BanStatus::Yours(None), "выбрано «никого»");
        assert_eq!(client.bans(), [(0, DRAVEN, false)]);

        // Человек вернулся к чемпиону из списка — вся пауза снова у него.
        client.my_ban().champion_id = DRAVEN;
        client.run(29_000);
        assert_eq!(client.bans(), [(0, DRAVEN, false), (19_700, DRAVEN, true)]);

        // Чемпион из списка, но не тот, до которого дошла очередь, — тоже выбор человека.
        let mut client = Client::ranked();
        client.my_ban().champion_id = SAMIRA;
        assert_eq!(client.run(29_000), BanStatus::Yours(Some(SAMIRA)));
        assert_eq!(client.bans(), []);
    }

    /// Человек сам выбрал того же чемпиона, что и программа: дальше ведём себя как обычно.
    #[test]
    fn adopts_the_same_choice() {
        let mut client = Client::ranked();
        client.my_ban().champion_id = DRAVEN;
        client.run(2_000);
        assert_eq!(client.bans(), [], "он уже стоит в клиенте");
        client.draft.my_team[0].champion_pick_intent = DRAVEN;
        client.run(29_000);
        assert_eq!(client.bans(), [(3_000, SAMIRA, false), (8_000, SAMIRA, true)]);
    }

    #[test]
    fn cancel_and_return() {
        let mut client = Client::ranked();
        client.run(3_000);
        client.skipped = true;
        assert_eq!(client.run(15_000), BanStatus::Skipped);
        assert_eq!(client.bans(), [(0, DRAVEN, false)]);
        client.skipped = false;
        client.run(29_000);
        assert_eq!(client.bans(), [(0, DRAVEN, false), (20_700, DRAVEN, true)], "пауза заново");
    }

    #[test]
    fn gives_up_on_a_champion_the_client_refuses() {
        let mut client = Client::ranked();
        client.refuses = vec![DRAVEN];
        let done = BanStatus::Done { champion: Some(SAMIRA), instead_of: Some((DRAVEN, Taken::Refused)) };
        assert_eq!(client.run(29_000), done);
        let tries = client.bans().iter().filter(|(_, champion, _)| *champion == DRAVEN).count();
        assert_eq!(tries, 3);

        // Не принимает никого — просим человека, а клиент больше не дёргаем.
        let mut client = Client::ranked();
        client.refuses = vec![DRAVEN, SAMIRA, YUUMI];
        assert_eq!(client.run(29_000), BanStatus::Refused);
        assert_eq!(client.bans().len(), 9);

        // Отвечает «хорошо», но ничего не делает.
        let mut client = Client::ranked();
        client.deaf = true;
        assert_eq!(client.run(29_000), BanStatus::Refused);
        assert_eq!(client.bans().len(), 9);
    }

    #[test]
    fn follows_the_role() {
        // Своего списка нет — общий; нет и его — баньте сами.
        let mut client = Client::ranked();
        client.settings.ban.bottom.champions.clear();
        client.run(100);
        assert_eq!(client.bans(), [(0, YUUMI, false)]);
        let mut client = Client::ranked();
        client.settings.ban = AutoBan { enabled: true, ..Default::default() };
        assert_eq!(client.run(29_000), BanStatus::NoList(Some(Position::Bottom)));
        // На роли без автобана не помогает и общий список.
        let mut client = Client::ranked();
        client.settings.ban.bottom.by_hand = true;
        assert_eq!(client.run(29_000), BanStatus::RoleOff(Position::Bottom));
        assert_eq!(client.bans(), []);

        // Поменялись местами с мидом — список уже его.
        let mut client = Client::ranked();
        client.settings.ban.middle.champions = vec![ZED];
        client.run(2_000);
        client.me().assigned_position = "MIDDLE".into();
        client.run(29_000);
        assert_eq!(client.bans(), [(0, DRAVEN, false), (2_700, ZED, false), (7_700, ZED, true)]);

        // Ролей нет (Арена) — общий список.
        let mut client = Client::ranked();
        client.draft.queue_id = Some(1750);
        client.settings.ban.arena = true;
        client.me().assigned_position.clear();
        client.run(100);
        assert_eq!(client.bans(), [(0, YUUMI, false)]);
    }

    #[test]
    fn stays_out_of_other_modes() {
        let mut client = Client::ranked();
        client.draft.queue_id = Some(700);
        assert_eq!(client.run(29_000), BanStatus::QueueOff, "в Clash по умолчанию выключен");
        for queue in [Some(450), Some(0), None] {
            client.draft.queue_id = queue;
            client.next_poll = 0;
            assert_eq!(client.run(29_000), BanStatus::NoBans);
        }
        // Режим знакомый, но бана вам в нём не дали.
        let mut unlucky = Client::ranked();
        unlucky.draft.actions[0].retain(|a| a.actor_cell_id != ME);
        assert_eq!(unlucky.run(29_000), BanStatus::NoBans);
        // Ходы клиент ещё не назвал — просто ждём.
        let mut early = Client::ranked();
        early.draft.actions.clear();
        assert_eq!(early.run(3_000), BanStatus::Ahead { champion: DRAVEN, instead_of: None });
        assert!(client.bans().is_empty() && unlucky.bans().is_empty() && early.bans().is_empty());
    }

    #[test]
    fn knows_when_the_ban_is_over() {
        // Забанил сам человек.
        let mut client = Client::ranked();
        (client.my_ban().champion_id, client.my_ban().completed) = (ZED, true);
        assert_eq!(client.run(1_000), BanStatus::Done { champion: Some(ZED), instead_of: None });
        // Никого: клиент пишет −1 или 0.
        for nobody in [-1, 0] {
            client.my_ban().champion_id = nobody;
            assert_eq!(client.run(client.next_poll), BanStatus::Done { champion: None, instead_of: None });
        }
        // Ход кончился без бана: дальше идёт показ банов, а потом выбор.
        let mut client = Client::ranked();
        client.skipped = true;
        client.my_ban().is_in_progress = false;
        client.draft.actions[1][0].is_in_progress = true;
        assert_eq!(client.run(1_000), BanStatus::Done { champion: None, instead_of: None });
        assert_eq!(client.bans(), []);
    }

    /// После банов поменялись местами с союзником: ваш бан — по-прежнему ваш, а не его.
    #[test]
    fn keeps_the_ban_after_swapping_places() {
        for skipped in [false, true] {
            let mut client = Client::ranked();
            client.skipped = skipped;
            client.run(5_800);
            for action in &mut client.draft.actions[0] {
                (action.is_in_progress, action.completed) = (false, true);
                if action.actor_cell_id != ME {
                    action.champion_id = ZED;
                }
            }
            client.draft.actions[1][0].is_in_progress = true;
            client.draft.local_player_cell_id = 1;
            let done = BanStatus::Done { champion: (!skipped).then_some(DRAVEN), instead_of: None };
            assert_eq!(client.run(10_000), done);
        }
    }

    /// Каждый ваш бан — отдельно: у второго свои номер, чемпион и пауза.
    #[test]
    fn handles_a_second_ban() {
        let mut client = Client::ranked();
        let second = LcuDraftAction { id: 50, actor_cell_id: ME, kind: "ban".into(), ..Default::default() };
        client.draft.actions.push(vec![second]);
        client.run(5_800);
        assert_eq!(client.bans(), [(0, DRAVEN, false), (5_000, DRAVEN, true)]);
        client.my_ban().is_in_progress = false;
        client.draft.actions[3][0].is_in_progress = true;
        client.run(20_000);
        assert_eq!(client.bans()[2..], [(6_700, SAMIRA, false), (11_700, SAMIRA, true)]);
    }

    /// Выключили и включили посреди паузы — ждём заново.
    #[test]
    fn switching_off_forgets_the_pause() {
        let mut client = Client::ranked();
        client.run(4_000);
        client.settings.ban.enabled = false;
        client.next_poll = 4_000;
        let step = |client: &mut Client, ms| {
            let tick = Tick { skipped: false, now: client.at(ms), unix_ms: EPOCH + ms as f64 };
            client.brain.step(&client.settings, &client.draft, tick)
        };
        assert_eq!(step(&mut client, 4_000).state.ban, None);
        client.settings.ban.enabled = true;
        client.next_poll = 6_000;
        client.run(29_000);
        assert_eq!(client.bans(), [(0, DRAVEN, false), (11_000, DRAVEN, true)]);
    }

    // ----- Заклинания ---------------------------------------------------------------

    const HEAL: u64 = 7;
    const IGNITE: u64 = 14;

    /// Тот же выбор чемпионов, но включены и клавиши заклинаний.
    fn with_spells(d: u64, f: u64) -> Client {
        let mut client = Client::ranked();
        client.settings.spells.enabled = true;
        client.settings.ban.moment = BanMoment::AtEnd;
        (client.me().spell1_id, client.me().spell2_id) = (d, f);
        client
    }

    fn spell_requests(client: &Client) -> Vec<(u64, u64, u64)> {
        let spells = |&(ms, request): &(u64, Request)| match request {
            Request::Spells { d, f } => Some((ms, d, f)),
            Request::Ban { .. } => None,
        };
        client.log.iter().filter_map(spells).collect()
    }

    #[test]
    fn puts_spells_back_on_their_keys() {
        let mut client = with_spells(HEAL, FLASH);
        client.run(0);
        let reversed = SpellStatus { d: HEAL, f: FLASH, note: SpellNote::Reversed };
        assert_eq!(client.state.spells, Some(reversed));
        client.run(3_000);
        assert_eq!(client.state.spells, Some(SpellStatus { d: FLASH, f: HEAL, note: SpellNote::Swapped }));
        assert_eq!(spell_requests(&client), [(0, FLASH, HEAL)]);

        // Выбрали другое заклинание, и клиент снова поставил скачок на F.
        (client.me().spell1_id, client.me().spell2_id) = (IGNITE, FLASH);
        client.run(6_000);
        assert_eq!(client.state.spells, Some(SpellStatus { d: FLASH, f: IGNITE, note: SpellNote::Swapped }));
        assert_eq!(spell_requests(&client).len(), 2);

        // Стоят как надо — не трогаем.
        let mut client = with_spells(FLASH, HEAL);
        client.run(6_000);
        assert_eq!(client.state.spells, Some(SpellStatus { d: FLASH, f: HEAL, note: SpellNote::InPlace }));
        assert_eq!(spell_requests(&client), []);
    }

    #[test]
    fn the_upper_spell_rule_wins() {
        let rule = |spell, key| SpellRule { spell, key };
        let keys = |rules: &[SpellRule]| SpellKeys { enabled: true, rules: rules.to_vec() };
        let usual = SpellKeys::default();
        assert_eq!(usual.needs_swap(FLASH, SMITE), Some(false));
        assert_eq!(usual.needs_swap(SMITE, FLASH), Some(true));
        assert_eq!(usual.needs_swap(SMITE, IGNITE), Some(true), "кара — на F");
        assert_eq!(usual.needs_swap(HEAL, IGNITE), None);
        // Обоим нужна D: главнее то, что выше.
        let both = [rule(IGNITE, SpellKey::D), rule(FLASH, SpellKey::D)];
        assert_eq!(keys(&both).needs_swap(FLASH, IGNITE), Some(true));
        assert_eq!(keys(&both).needs_swap(IGNITE, FLASH), Some(false));
        // Арена и режим Jade: те же заклинания под другими номерами.
        assert_eq!(usual.needs_swap(2201, 2202), Some(true));
        assert_eq!(usual.needs_swap(74, 711), Some(false));
        assert_eq!(keys(&[]).needs_swap(FLASH, SMITE), None);
    }

    #[test]
    fn does_not_argue_about_spells_forever() {
        // Клиент не слушается: три попытки — и хватит.
        let mut client = with_spells(HEAL, FLASH);
        client.deaf = true;
        client.run(29_000);
        assert_eq!(client.state.spells.map(|s| s.note), Some(SpellNote::Refused));
        assert_eq!(spell_requests(&client).len(), 3);

        // Кто-то упорно возвращает их обратно.
        let mut client = with_spells(HEAL, FLASH);
        for ms in (0..60_000).step_by(500) {
            client.run(ms);
            (client.me().spell1_id, client.me().spell2_id) = (HEAL, FLASH);
        }
        assert!(spell_requests(&client).len() <= MAX_SWAPS as usize);
        assert_eq!(client.state.spells.map(|s| s.note), Some(SpellNote::Refused));
    }

    #[test]
    fn leaves_unknown_spells_alone() {
        let mut client = with_spells(0, 0);
        client.run(1_000);
        assert_eq!(client.state.spells, None, "клиент их ещё не назвал");
        let mut client = with_spells(HEAL, IGNITE);
        client.run(1_000);
        assert_eq!(client.state.spells.map(|s| s.note), Some(SpellNote::NoRule));
        // Игра уже запускается — поздно.
        let mut client = with_spells(HEAL, FLASH);
        client.draft.timer.phase = "GAME_STARTING".into();
        client.run(5_000);
        assert_eq!(spell_requests(&client), []);
    }

    // ----- Настройки ----------------------------------------------------------------

    #[test]
    fn settings_survive_a_restart() {
        let mut settings = DraftSettings::default();
        assert!(!settings.is_on(), "по умолчанию программа ни во что не вмешивается");
        settings.ban.enabled = true;
        settings.ban.moment = BanMoment::AtEnd;
        settings.ban.list_mut(BanSlot::Role(Position::Utility)).by_hand = true;
        settings.ban.list_mut(BanSlot::Any).add(YUUMI);
        settings.spells.rules.push(SpellRule { spell: IGNITE, key: SpellKey::F });
        assert_eq!(DraftSettings::from_json(Some(&settings.to_json())), settings);

        // Записи нет, она испорчена, в ней чего-то не хватает или есть незнакомое.
        assert_eq!(DraftSettings::from_json(None), DraftSettings::default());
        assert_eq!(DraftSettings::from_json(Some("{")), DraftSettings::default());
        let partial = DraftSettings::from_json(Some(r#"{"ban":{"enabled":true,"new":1}}"#));
        assert!(partial.ban.enabled && partial.ban.ranked && !partial.ban.clash);
        assert_eq!(partial.spells, SpellKeys::default());
    }

    #[test]
    fn ban_lists() {
        let mut list = BanList { champions: vec![], by_hand: true };
        for id in [1, 2, 2, 3, 4, 5, 6] {
            list.add(id);
        }
        assert_eq!(list.champions, [1, 2, 3, 4, 5], "не больше пяти и без повторов");
        assert!(!list.by_hand, "выбрали, кого банить, — автобан на роли нужен");

        let mut ban = AutoBan::default();
        assert!(ban.is_empty());
        ban.top.champions = vec![7, 8];
        ban.any.champions = vec![8, 9];
        assert!(!ban.is_empty());
        assert_eq!(ban.order(Some(Position::Top)), [7, 8, 9], "свой список, потом общий, без повторов");
        assert_eq!(ban.order(Some(Position::Jungle)), [8, 9]);
        assert_eq!(ban.order(None), [8, 9]);
    }

    #[test]
    fn queues() {
        let ban = AutoBan::default();
        for (queue, expected) in [
            (420, QueueBans::On),
            (440, QueueBans::On),
            (710, QueueBans::On),
            (400, QueueBans::On),
            (700, QueueBans::Off),
            (720, QueueBans::Off),
            (1750, QueueBans::Off),
            (450, QueueBans::Unknown),
            (0, QueueBans::Unknown),
        ] {
            assert_eq!(ban.in_queue(queue), expected, "{queue}");
        }
    }

    #[test]
    fn spell_names() {
        assert_eq!(spell_name(FLASH), "скачок");
        assert_eq!(spell_name(2202), "скачок");
        assert_eq!(spell_name(13), "ясность");
        assert_eq!(spell_name(54), "другое");
        let mut ids: Vec<u64> = SPELLS.iter().flat_map(|(id, _, same)| same.iter().chain([id])).copied().collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count, "номер принадлежит одному заклинанию");
    }
}
