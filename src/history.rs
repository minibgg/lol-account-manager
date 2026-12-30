//! История рангов: как менялись LP, что изменилось после игры («Победа · +19 LP»)
//! и сводка игровой сессии.
//!
//! Точки истории записывает база (storage/db.rs) при каждом обновлении аккаунта,
//! если ранг изменился. Здесь — только чистые функции над ними и над играми из архива:
//! без базы и egui, поэтому их легко проверить тестами.

use std::collections::HashMap;

use crate::riot::{Division, MatchSummary, RankedQueues, RankedStats, Tier};

/// Секунд в сутках.
pub const DAY: i64 = 86_400;

/// Сколько дней истории загружаем вместе со списком аккаунтов (и одну точку до этого —
/// с какого ранга начинался период).
pub const HISTORY_DAYS: i64 = 120;

/// Перерыв дольше этого — новая игровая сессия.
pub const SESSION_GAP: i64 = 3 * 3600;
/// Ради сессии смотрим не дальше этого: столько без перерывов не играют.
const SESSION_MAX: i64 = 2 * DAY;

/// На столько часы компьютера могут отставать от часов Riot. Короче ранговая игра не бывает.
const CLOCK_SLACK: i64 = 10 * 60;

/// «Лестница» (см. [`ladder`]): с этой отметки начинается Мастер.
pub const APEX_BASE: i32 = Tier::Master as i32 * 400;

/// Тиры с дивизионами — по порядку, индекс = номер в [`ladder`].
const DIVISION_TIERS: [Tier; 7] = [
    Tier::Iron,
    Tier::Bronze,
    Tier::Silver,
    Tier::Gold,
    Tier::Platinum,
    Tier::Emerald,
    Tier::Diamond,
];
const DIVISIONS: [Division; 4] = [Division::Four, Division::Three, Division::Two, Division::One];

/// Рейтинговая очередь.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Queue {
    Solo,
    Flex,
}

impl Queue {
    pub const ALL: [Self; 2] = [Self::Solo, Self::Flex];

    /// Как очередь записана в базе.
    pub fn key(self) -> &'static str {
        match self {
            Self::Solo => "solo",
            Self::Flex => "flex",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|q| q.key() == key)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Solo => "Solo/Duo 5×5",
            Self::Flex => "Flex 5×5",
        }
    }

    /// Вторая рейтинговая очередь.
    pub fn other(self) -> Self {
        match self {
            Self::Solo => Self::Flex,
            Self::Flex => Self::Solo,
        }
    }

    /// Очередь, в которой сыграна игра (по `queue_id` Riot): 420 — Solo/Duo, 440 — Flex.
    pub fn from_queue_id(queue_id: i32) -> Option<Self> {
        match queue_id {
            420 => Some(Self::Solo),
            440 => Some(Self::Flex),
            _ => None,
        }
    }

    /// Ранг этой очереди из пары Solo/Flex.
    pub fn stats(self, ranked: &RankedQueues) -> Option<&RankedStats> {
        match self {
            Self::Solo => ranked.solo.as_ref(),
            Self::Flex => ranked.flex.as_ref(),
        }
    }
}

/// Ранг в одной очереди в момент обновления.
#[derive(Debug, Clone, PartialEq)]
pub struct RankPoint {
    pub queue: Queue,
    /// Unix-время, секунды.
    pub taken_at: i64,
    pub stats: RankedStats,
}

/// Ранговая игра из архива: по ним считается сессия и оценивается сгорание ранга (decay.rs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RankedGame {
    pub queue: Queue,
    /// Начало и конец, unix-время.
    pub started_at: i64,
    pub ended_at: i64,
    pub win: bool,
}

impl RankedGame {
    /// `None` — игра не ранговая или это ремейк: ранг он не меняет.
    pub fn from_summary(game: &MatchSummary) -> Option<Self> {
        let queue = Queue::from_queue_id(game.queue_id).filter(|_| !game.remake)?;
        Some(Self {
            queue,
            started_at: game.played_at,
            ended_at: game.played_at + i64::from(game.duration_secs),
            win: game.win,
        })
    }
}

/// Ранг одним числом — чтобы рисовать график и считать разницу LP через границы
/// дивизионов. Каждый дивизион — 100 LP: Железо IV 0 LP = 0, Железо III 0 LP = 100, …,
/// Мастер 0 LP = 2800. У Мастера, Грандмастера и Претендента общая шкала LP.
pub fn ladder(stats: &RankedStats) -> i32 {
    if stats.tier.is_apex() {
        APEX_BASE + stats.lp
    } else {
        // `as i32` у enum без полей — номер варианта по порядку объявления
        // (Iron = 0 … Diamond = 6; Four = 0 … One = 3).
        stats.tier as i32 * 400 + stats.division as i32 * 100 + stats.lp
    }
}

/// Какой дивизион на этой высоте «лестницы» (для подписей графика): 1350 → Золото III.
/// Мастер и выше — без дивизиона.
pub fn division_at(value: i32) -> (Tier, Option<Division>) {
    if value >= APEX_BASE {
        return (Tier::Master, None);
    }
    let value = value.max(0);
    let tier = DIVISION_TIERS[(value / 400) as usize];
    let division = DIVISIONS[((value % 400) / 100) as usize];
    (tier, Some(division))
}

/// «Золото III» / «Мастер» — подпись деления графика.
pub fn division_label(value: i32) -> String {
    match division_at(value) {
        (tier, Some(division)) => format!("{} {}", tier.label_ru(), division.roman()),
        (tier, None) => tier.label_ru().to_string(),
    }
}

/// Ранг изменился (стоит записать новую точку истории)? Поражения сравниваем, только
/// если они известны в обеих записях: клиент League скрывает их у чужих аккаунтов.
pub fn has_progress(old: &RankedStats, new: &RankedStats) -> bool {
    old.tier != new.tier
        || old.division != new.division
        || old.lp != new.lp
        || old.wins != new.wins
        || matches!((old.losses, new.losses), (Some(a), Some(b)) if a != b)
}

/// Обе записи — из одного сезона? В начале сезона Riot сбрасывает ранг, и разница с прошлым
/// сезоном — это не LP, проигранные в играх. О самом сбросе Riot API не сообщает, поэтому
/// узнаём его по числам: игр стало меньше или ранг упал ниже, чем мог бы от игр.
pub fn same_season(from: &RankedStats, to: &RankedStats) -> bool {
    /// Столько LP одна игра не отнимет: обычно 15–50.
    const GAME: i32 = 100;
    let losses = from.losses.zip(to.losses);
    let fell = ladder(from) - ladder(to);

    // Внутри сезона победы и поражения только растут. Но Riot API может ответить с
    // опозданием, рангом на игру-две раньше, — тогда и LP отличаются немного.
    let missing = from.wins.saturating_sub(to.wins) + losses.map_or(0, |(from, to)| from.saturating_sub(to));
    let restarted = missing > 2 || (missing > 0 && fell.abs() > 2 * GAME);

    // Столько LP эти поражения отнять не могли (плюс две игры — запас на штрафы за выход из
    // выбора чемпионов). Без игр ранг падает и от сгорания, но не ниже Изумруда.
    let dropped = to.tier < Tier::Emerald
        && losses.is_some_and(|(from, to)| fell > GAME * (to.saturating_sub(from) as i32 + 2));

    !restarted && !dropped
}

/// «+19 LP», «−7 LP», «±0 LP».
pub fn signed_lp(lp: i32) -> String {
    match lp {
        0 => "±0 LP".to_string(),
        lp if lp > 0 => format!("+{lp} LP"),
        lp => format!("−{} LP", -lp),
    }
}

// ----- Изменение за период --------------------------------------------------

/// Сколько LP, побед и поражений добавилось между двумя рангами.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    pub lp: i32,
    pub wins: u32,
    /// `None` — поражения неизвестны (см. [`RankedStats::losses`]).
    pub losses: Option<u32>,
}

impl Progress {
    /// Для двух рангов одного сезона (см. [`same_season`]).
    pub fn between(from: &RankedStats, to: &RankedStats) -> Self {
        Self {
            lp: ladder(to) - ladder(from),
            // saturating_sub — не уходить ниже нуля (Riot API ответил рангом на игру раньше).
            wins: to.wins.saturating_sub(from.wins),
            losses: match (from.losses, to.losses) {
                (Some(from), Some(to)) => Some(to.saturating_sub(from)),
                _ => None,
            },
        }
    }

    /// Сумма двух изменений.
    fn plus(self, other: Self) -> Self {
        Self {
            lp: self.lp + other.lp,
            wins: self.wins + other.wins,
            losses: self.losses.zip(other.losses).map(|(a, b)| a + b),
        }
    }

    /// Сколько игр; `None`, если поражения неизвестны.
    pub fn games(&self) -> Option<u32> {
        Some(self.wins + self.losses?)
    }

    /// «3W 2L» или «3 победы», если поражения неизвестны.
    pub fn record(&self) -> String {
        match self.losses {
            Some(losses) => format!("{}W {losses}L", self.wins),
            None => format!("{}W", self.wins),
        }
    }
}

/// Точки одной очереди по порядку времени.
fn of_queue(history: &[RankPoint], queue: Queue) -> Vec<&RankPoint> {
    history.iter().filter(|p| p.queue == queue).collect()
}

/// Что изменилось в очереди с момента `since`: последняя точка против ранга на момент
/// `since` (последней точки до него, а если истории тогда ещё не было — первой после).
/// Если внутри периода сбросили сезон, складываются изменения до сброса и после него.
/// `None` — за период ничего не менялось или сравнивать не с чем.
pub fn progress_since(history: &[RankPoint], queue: Queue, since: i64) -> Option<Progress> {
    let points = of_queue(history, queue);
    let base = points.iter().rposition(|p| p.taken_at < since).unwrap_or(0);
    points[base..]
        // chunk_by режет список там, где условие для соседей не выполнено, — по сезонам.
        .chunk_by(|a, b| same_season(&a.stats, &b.stats))
        .filter(|season| season.len() > 1) // точка одна — сравнивать не с чем
        .map(|season| Progress::between(&season[0].stats, &season[season.len() - 1].stats))
        .reduce(Progress::plus)
}

/// Изменения по очереди — пары (предыдущая точка, точка), новые первыми. Сброса сезона
/// среди них нет: это не результат игр.
pub fn steps(history: &[RankPoint], queue: Queue) -> Vec<(&RankPoint, &RankPoint)> {
    of_queue(history, queue)
        .windows(2)
        .rev()
        .map(|pair| (pair[0], pair[1]))
        .filter(|(before, after)| same_season(&before.stats, &after.stats))
        .collect()
}

/// Из каких игр одно изменение ранга: ровно одна победа, ровно одно поражение или
/// несколько игр сразу (приложение было закрыто) — тогда видна только сумма LP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepGames {
    Win,
    Loss,
    Several,
}

impl Progress {
    pub fn step_games(&self) -> StepGames {
        match (self.wins, self.losses) {
            // Поражения скрыты, но победа одна и LP не упали — считаем, что игра одна.
            (1, Some(0) | None) if self.lp >= 0 => StepGames::Win,
            (0, Some(1)) => StepGames::Loss,
            _ => StepGames::Several,
        }
    }
}

/// Среднее LP и сколько игр в нём учтено; `None` — таких игр не было.
pub type LpAverage = Option<(i32, u32)>;

/// Средние LP за одну победу и за одно поражение.
/// Изменения сразу за несколько игр не учитываются: в них не разделить, что за что.
pub fn lp_averages(steps: &[Progress]) -> (LpAverage, LpAverage) {
    let average = |kind: StepGames| {
        let lps: Vec<i32> = steps.iter().filter(|p| p.step_games() == kind).map(|p| p.lp).collect();
        let n = lps.len() as u32;
        (n > 0).then(|| ((lps.iter().sum::<i32>() as f32 / n as f32).round() as i32, n))
    };
    (average(StepGames::Win), average(StepGames::Loss))
}

// ----- Ранг после игры ------------------------------------------------------

/// Ранг аккаунта после ранговой игры — для столбца «ранг после игры» в окне «Все игры».
#[derive(Debug, Clone, PartialEq)]
pub struct GameRank {
    pub after: RankedStats,
    /// На сколько LP ранг изменился с предыдущей записи истории. `None` — та запись из
    /// прошлого сезона (игра — первая в новом).
    pub lp: Option<i32>,
    /// Сколько игр сыграно между двумя записями. 1 — изменение именно за эту игру;
    /// больше — приложение было закрыто, и `lp` — сумма за несколько игр.
    pub games: usize,
}

/// Сопоставляет игры с историей рангов: номер игры → ранг после неё.
///
/// История — это записи «ранг в момент обновления». Игра, закончившаяся между двумя
/// соседними записями своей очереди, и дала разницу между ними. Если между записями
/// несколько игр, разница достаётся самой новой из них (с пометкой, за сколько игр),
/// остальные остаются без ранга. Ремейки ранг не меняют и не учитываются.
pub fn game_ranks(history: &[RankPoint], games: &[MatchSummary]) -> HashMap<String, GameRank> {
    let mut out = HashMap::new();
    for queue in Queue::ALL {
        let points = of_queue(history, queue);
        // Ранговые игры очереди: (когда закончилась, игра), от старых к новым.
        let mut played: Vec<(i64, &MatchSummary)> = games
            .iter()
            .filter(|g| !g.remake && Queue::from_queue_id(g.queue_id) == Some(queue))
            .map(|g| (g.played_at + i64::from(g.duration_secs), g))
            .collect();
        played.sort_by_key(|(ended, _)| *ended);
        // windows(2) — все пары соседних записей.
        for pair in points.windows(2) {
            let (before, after) = (pair[0], pair[1]);
            // partition_point — двоичный поиск: сколько игр закончилось не позже момента.
            let from = played.partition_point(|(ended, _)| *ended <= before.taken_at);
            let to = played.partition_point(|(ended, _)| *ended <= after.taken_at);
            if let Some((_, newest)) = played[from..to].last() {
                out.insert(
                    newest.id.clone(),
                    GameRank {
                        after: after.stats.clone(),
                        lp: same_season(&before.stats, &after.stats)
                            .then(|| ladder(&after.stats) - ladder(&before.stats)),
                        games: to - from,
                    },
                );
            }
        }
    }
    out
}

// ----- Что изменилось после обновления --------------------------------------

/// Изменение ранга в одной очереди (для карточки «после игры»).
#[derive(Debug, Clone, PartialEq)]
pub struct RankChange {
    pub queue: Queue,
    /// `None` — до этого ранга не было (закончилась калибровка) или он из прошлого сезона.
    pub before: Option<RankedStats>,
    pub after: RankedStats,
}

impl RankChange {
    /// `None` — сравнивать не с чем (калибровка).
    pub fn progress(&self) -> Option<Progress> {
        self.before.as_ref().map(|before| Progress::between(before, &self.after))
    }

    /// Сменился дивизион или тир: `Some(true)` — повышение, `Some(false)` — понижение.
    pub fn promotion(&self) -> Option<bool> {
        let before = self.before.as_ref()?;
        let old = (before.tier, before.division);
        let new = (self.after.tier, self.after.division);
        (old != new).then_some(new > old)
    }
}

/// Что изменилось в рангах после обновления. Пустой список — ничего.
pub fn rank_changes(before: &RankedQueues, after: &RankedQueues) -> Vec<RankChange> {
    Queue::ALL
        .into_iter()
        .filter_map(|queue| {
            let new = queue.stats(after)?;
            let old = queue.stats(before).filter(|old| same_season(old, new));
            // is_none_or: ранга не было (калибровка, новый сезон) или он изменился.
            old.is_none_or(|old| has_progress(old, new)).then(|| RankChange {
                queue,
                before: old.cloned(),
                after: new.clone(),
            })
        })
        .collect()
}

// ----- Игровая сессия --------------------------------------------------------

/// Итог сессии в одной очереди.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueResult {
    pub queue: Queue,
    pub wins: u32,
    pub losses: u32,
    /// `None` — LP за эти игры не посчитать: ранга прямо перед ними программа не видела.
    pub lp: Option<i32>,
}

/// Ранговые игры без долгих перерывов: сколько сыграно и сколько LP получено.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Начало первой игры (unix-время).
    pub started_at: i64,
    /// Очереди, в которых за сессию играли.
    pub queues: Vec<QueueResult>,
}

impl Session {
    pub fn wins(&self) -> u32 {
        self.queues.iter().map(|q| q.wins).sum()
    }

    pub fn losses(&self) -> u32 {
        self.queues.iter().map(|q| q.losses).sum()
    }
}

/// Текущая сессия: ранговые игры, между которыми не было перерывов дольше [`SESSION_GAP`],
/// и последняя закончилась не раньше `SESSION_GAP` назад.
///
/// `games` — игры из архива, `since` — с какого момента программа следит за аккаунтом: что
/// было раньше, в сессию не входит. Всё — по порядку времени.
pub fn session(history: &[RankPoint], games: &[RankedGame], since: i64, now: i64) -> Option<Session> {
    let games = &games[games.partition_point(|g| g.ended_at < now - SESSION_MAX)..];
    let mut played = games.to_vec();
    for queue in Queue::ALL {
        played.extend(unrecorded(history, games, queue, now - SESSION_MAX));
    }
    played.retain(|g| g.ended_at > since);
    played.sort_by_key(|g| g.ended_at);
    if now - played.last()?.ended_at > SESSION_GAP {
        return None;
    }
    // Идём назад, пока перерывы между играми короче SESSION_GAP.
    let mut start = played.len() - 1;
    while start > 0 && played[start].started_at - played[start - 1].ended_at <= SESSION_GAP {
        start -= 1;
    }
    let played = &played[start..];
    let queues = Queue::ALL
        .into_iter()
        .filter_map(|queue| {
            let mine: Vec<&RankedGame> = played.iter().filter(|g| g.queue == queue).collect();
            let first = mine.first()?;
            let wins = mine.iter().filter(|g| g.win).count() as u32;
            let losses = mine.len() as u32 - wins;
            // LP — от последнего ранга перед первой игрой. Он годится, если с тех пор ранг изменили
            // ровно эти игры. Если программа была закрыта и до сессии играли ещё, LP не разделить.
            let lp = [first.ended_at, first.started_at].into_iter().find_map(|since| {
                let progress = progress_since(history, queue, since)?;
                (progress.wins == wins && progress.losses == Some(losses)).then_some(progress.lp)
            });
            Some(QueueResult { queue, wins, losses, lp })
        })
        .collect();
    Some(Session { started_at: played[0].started_at, queues })
}

/// Игры, которые видны только по рангу: он после игры уже новый, а в архив она ещё не попала
/// (свежий список игр клиент League отдаёт не сразу). Время такой игры — когда записан ранг.
fn unrecorded(history: &[RankPoint], games: &[RankedGame], queue: Queue, since: i64) -> Vec<RankedGame> {
    let points = of_queue(history, queue);
    // Точка перед `since` тоже нужна: с ней сравниваем первую после.
    let points = &points[points.partition_point(|p| p.taken_at < since).saturating_sub(1)..];
    let mut out = Vec::new();
    // Сколько побед и поражений уже видели. Riot API может ответить с опозданием, рангом на игру
    // раньше, — тогда одна и та же игра появилась бы дважды.
    let mut seen = points.first().map_or((0, 0), |p| (p.stats.wins, p.stats.losses.unwrap_or(0)));
    for pair in points.windows(2) {
        let (before, after) = (pair[0], pair[1]);
        let total = (after.stats.wins, after.stats.losses.unwrap_or(seen.1));
        if !same_season(&before.stats, &after.stats) {
            seen = total;
            continue;
        }
        let (wins, losses) = (total.0.saturating_sub(seen.0), total.1.saturating_sub(seen.1));
        seen = (seen.0.max(total.0), seen.1.max(total.1));
        // Несколько игр за долгий срок: какие из них недавние, не понять.
        if wins + losses != 1 && after.taken_at - before.taken_at > SESSION_GAP {
            continue;
        }
        for (win, count) in [(true, wins), (false, losses)] {
            let recorded = games
                .iter()
                .filter(|g| g.queue == queue && g.win == win)
                .filter(|g| g.ended_at > before.taken_at && g.ended_at <= after.taken_at + CLOCK_SLACK)
                .count() as u32;
            let at = after.taken_at;
            let game = RankedGame { queue, started_at: at, ended_at: at, win };
            out.extend((recorded..count).map(|_| game));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(tier: Tier, division: Division, lp: i32, wins: u32, losses: Option<u32>) -> RankedStats {
        RankedStats {
            tier,
            division,
            lp,
            wins,
            losses,
        }
    }

    fn gold(division: Division, lp: i32, wins: u32, losses: u32) -> RankedStats {
        stats(Tier::Gold, division, lp, wins, Some(losses))
    }

    fn point(queue: Queue, taken_at: i64, stats: RankedStats) -> RankPoint {
        RankPoint { queue, taken_at, stats }
    }

    /// Ранг в конце прошлого сезона: Платина II.
    fn platinum(lp: i32, wins: u32, losses: u32) -> RankedStats {
        stats(Tier::Platinum, Division::Two, lp, wins, Some(losses))
    }

    fn iron(division: Division, lp: i32, wins: u32, losses: u32) -> RankedStats {
        stats(Tier::Iron, division, lp, wins, Some(losses))
    }

    /// Ранговая игра: началась в `started`, шла 30 минут.
    fn ranked_game(id: &str, queue_id: i32, started: i64) -> MatchSummary {
        MatchSummary {
            id: id.into(),
            win: true,
            remake: false,
            queue_id,
            played_at: started,
            duration_secs: 1800,
            stats_version: 0,
            me: Default::default(),
        }
    }

    #[test]
    fn games_get_the_rank_recorded_after_them() {
        let history = [
            point(Queue::Solo, 1_000, gold(Division::Two, 40, 10, 5)),
            point(Queue::Solo, 5_000, gold(Division::Two, 59, 11, 5)),
            point(Queue::Flex, 6_000, gold(Division::Four, 10, 1, 1)),
            // Приложение было закрыто: следующая запись — после двух игр и перехода дивизиона.
            point(Queue::Solo, 20_000, gold(Division::One, 5, 12, 6)),
        ];
        let mut remake = ranked_game("RU_5", 420, 12_000);
        remake.remake = true;
        let games = [
            ranked_game("RU_0", 420, -5_000),   // до первой записи — сравнить не с чем
            ranked_game("RU_1", 420, 2_000),  // закончилась в 3800 → запись 5000
            ranked_game("RU_2", 450, 5_500),  // ARAM
            ranked_game("RU_3", 420, 8_000),  // обе — перед записью 20000
            ranked_game("RU_4", 420, 15_000),
            remake,
            ranked_game("RU_6", 440, 7_000),  // Flex: одна запись — сравнить не с чем
        ];
        let ranks = game_ranks(&history, &games);
        assert_eq!(ranks.len(), 2);
        assert_eq!((ranks["RU_1"].lp, ranks["RU_1"].games, ranks["RU_1"].after.lp), (Some(19), 1, 59));
        // Самая новая из двух получает сумму: Золото II 59 → Золото I 5 = +46.
        assert_eq!((ranks["RU_4"].lp, ranks["RU_4"].games), (Some(46), 2));
        assert_eq!(ranks["RU_4"].after.division, Division::One);
    }

    /// Новый сезон: игр стало меньше или ранг упал сильнее, чем могли отнять поражения.
    #[test]
    fn new_season_is_recognised() {
        let last = platinum(35, 244, 239);
        let new = |wins, losses| stats(Tier::Iron, Division::Four, 0, wins, losses);
        assert!(!same_season(&last, &new(1, Some(0))), "после калибровки");
        assert!(!same_season(&last, &new(0, None)), "поражения скрыты — видно по победам");
        assert!(!same_season(&last, &platinum(35, 60, 50)), "ранг успели вернуть, но игр меньше");
        assert!(!same_season(&iron(Division::Four, 40, 30, 45), &new(0, Some(1))), "ранг и был на дне");
        // В прошлом сезоне сыграли только калибровку: игр почти столько же, а ранг другой.
        let placed = stats(Tier::Silver, Division::Four, 10, 3, Some(2));
        assert!(!same_season(&placed, &new(3, Some(0))));
        // Riot не обнулил победы и поражения — столько LP одна игра всё равно не отнимет.
        assert!(!same_season(&last, &new(244, Some(240))));
    }

    /// Обычные изменения, даже большие, за новый сезон не принимаются.
    #[test]
    fn usual_changes_stay_in_one_season() {
        let last = platinum(35, 244, 239);
        assert!(same_season(&last, &last.clone()));
        assert!(same_season(&last, &platinum(54, 245, 239)), "победа");
        assert!(same_season(&last, &platinum(0, 244, 240)), "поражение");
        // Приложение было закрыто: 4 победы и 24 поражения — с Платины II до Золота II.
        let unlucky = stats(Tier::Gold, Division::Two, 35, 248, Some(263));
        assert!(same_season(&last, &unlucky));
        // Поражения скрыты: сколько их было, неизвестно — такое падение возможно.
        assert!(same_season(&last, &RankedStats { losses: None, ..unlucky }));
        // Ранг сгорал неделю без игр: Алмаз II → Изумруд I.
        let diamond = stats(Tier::Diamond, Division::Two, 40, 120, Some(110));
        assert!(same_season(&diamond, &stats(Tier::Emerald, Division::One, 75, 120, Some(110))));
        // Riot API ответил с опозданием — рангом на игру раньше.
        assert!(same_season(&last, &platinum(56, 244, 238)));
        assert!(same_season(&last, &platinum(16, 243, 239)));
    }

    /// Сброс сезона внутри периода: игры до него и после него считаются, а сам скачок — нет.
    #[test]
    fn season_reset_is_not_lost_lp() {
        let now = 100 * DAY;
        let history = vec![
            point(Queue::Solo, now - 9 * DAY, platinum(55, 244, 238)),
            point(Queue::Solo, now - 5 * DAY, platinum(35, 244, 239)),
            point(Queue::Solo, now - 3 * DAY, iron(Division::Four, 0, 1, 0)), // калибровка
            point(Queue::Solo, now - 2 * DAY, iron(Division::Three, 10, 2, 0)),
            point(Queue::Solo, now - DAY, iron(Division::Four, 90, 2, 1)),
        ];
        // −20 в прошлом сезоне, +110 и −20 в новом.
        let week = progress_since(&history, Queue::Solo, now - 7 * DAY).unwrap();
        assert_eq!((week.lp, week.wins, week.losses), (70, 1, Some(2)));
        let changes: Vec<i32> = steps(&history, Queue::Solo)
            .iter()
            .map(|(before, after)| Progress::between(&before.stats, &after.stats).lp)
            .collect();
        assert_eq!(changes, [-20, 110, -20], "в списке — те же изменения, без сброса");

        // Период целиком в новом сезоне.
        let after_reset = progress_since(&history, Queue::Solo, now - 3 * DAY / 2).unwrap();
        assert_eq!((after_reset.lp, after_reset.wins, after_reset.losses), (-20, 0, Some(1)));
        // За период — только калибровка: сравнивать не с чем.
        assert_eq!(progress_since(&history[..3], Queue::Solo, now - 4 * DAY), None);

        // Поражения одного из сезонов неизвестны — значит, и сумма тоже.
        let mut hidden = history;
        hidden[4].stats.losses = None;
        let week = progress_since(&hidden, Queue::Solo, now - 7 * DAY).unwrap();
        assert_eq!((week.lp, week.losses), (70, None));
    }

    /// Первая игра сезона: ранг после неё есть, а сравнить его не с чем.
    #[test]
    fn first_game_of_a_season_has_no_lp_change() {
        let history = [
            point(Queue::Solo, 1_000, platinum(35, 244, 239)),
            point(Queue::Solo, 5_000, iron(Division::Four, 0, 1, 0)),
            point(Queue::Solo, 9_000, iron(Division::Three, 10, 2, 0)),
        ];
        let games = [ranked_game("RU_1", 420, 2_000), ranked_game("RU_2", 420, 6_000)];
        let ranks = game_ranks(&history, &games);
        assert_eq!((ranks["RU_1"].after.tier, ranks["RU_1"].lp), (Tier::Iron, None));
        assert_eq!((ranks["RU_2"].after.lp, ranks["RU_2"].lp), (10, Some(110)));
    }

    #[test]
    fn ladder_is_continuous_across_divisions_and_apex() {
        assert_eq!(ladder(&stats(Tier::Iron, Division::Four, 0, 0, None)), 0);
        assert_eq!(ladder(&gold(Division::Three, 50, 0, 0)), 3 * 400 + 100 + 50);
        // Алмаз I 100 LP — то же, что Мастер 0 LP.
        assert_eq!(ladder(&stats(Tier::Diamond, Division::One, 100, 0, None)), APEX_BASE);
        assert_eq!(ladder(&stats(Tier::Grandmaster, Division::One, 350, 0, None)), APEX_BASE + 350);

        assert_eq!(division_label(1250), "Золото IV");
        assert_eq!(division_label(1350), "Золото III");
        assert_eq!(division_label(0), "Железо IV");
        assert_eq!(division_label(APEX_BASE + 10), "Мастер");
        assert_eq!(signed_lp(19), "+19 LP");
        assert_eq!(signed_lp(-7), "−7 LP");
        assert_eq!(signed_lp(0), "±0 LP");
    }

    #[test]
    fn progress_ignores_unknown_losses() {
        let old = gold(Division::Two, 40, 10, 8);
        assert!(!has_progress(&old, &old.clone()));
        assert!(has_progress(&old, &gold(Division::Two, 40, 10, 9)), "поражение на 0 LP");
        // Поражения скрыты в новой записи — по ним не сравниваем.
        let hidden = stats(Tier::Gold, Division::Two, 40, 10, None);
        assert!(!has_progress(&old, &hidden));

        // Повышение: Золото II 90 → Золото I 8 = +18 LP.
        let p = Progress::between(&gold(Division::Two, 90, 10, 8), &gold(Division::One, 8, 11, 8));
        assert_eq!((p.lp, p.wins, p.losses), (18, 1, Some(0)));
        assert_eq!(p.record(), "1W 0L");
        assert_eq!(Progress::between(&old, &hidden).losses, None);
    }

    #[test]
    fn rank_changes_and_promotions() {
        let before = RankedQueues {
            solo: Some(gold(Division::Two, 90, 10, 8)),
            flex: None,
        };
        let after = RankedQueues {
            solo: Some(gold(Division::One, 8, 11, 8)),
            flex: Some(stats(Tier::Silver, Division::One, 0, 6, Some(4))),
        };
        let changes = rank_changes(&before, &after);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].queue, Queue::Solo);
        assert_eq!(changes[0].promotion(), Some(true));
        assert_eq!(changes[0].progress().unwrap().lp, 18);
        // Flex: ранга не было — закончилась калибровка.
        assert_eq!(changes[1].before, None);
        assert_eq!(changes[1].promotion(), None);

        assert!(rank_changes(&after, &after).is_empty());
        let demoted = RankChange {
            queue: Queue::Solo,
            before: after.solo.clone(),
            after: gold(Division::Two, 75, 11, 9),
        };
        assert_eq!(demoted.promotion(), Some(false));
    }

    /// Первая игра после сброса — как калибровка: без «понижения» и минус полутора тысяч LP.
    #[test]
    fn season_reset_looks_like_a_placement() {
        let queues = |solo| RankedQueues { solo: Some(solo), flex: None };
        let new = iron(Division::Four, 0, 1, 0);
        let changes = rank_changes(&queues(platinum(35, 244, 239)), &queues(new.clone()));
        assert_eq!(changes, [RankChange { queue: Queue::Solo, before: None, after: new }]);
        assert_eq!((changes[0].progress(), changes[0].promotion()), (None, None));
    }

    #[test]
    fn progress_and_series_over_a_period() {
        let now = 100 * DAY;
        let history = vec![
            point(Queue::Solo, now - 20 * DAY, gold(Division::Three, 20, 1, 1)),
            point(Queue::Flex, now - 6 * DAY, gold(Division::Four, 0, 1, 0)),
            point(Queue::Solo, now - 5 * DAY, gold(Division::Three, 40, 2, 1)),
            point(Queue::Solo, now - DAY, gold(Division::Two, 10, 4, 1)),
        ];
        // За неделю: от Золота III 20 LP (точка до периода) до Золота II 10 LP = +90.
        let week = progress_since(&history, Queue::Solo, now - 7 * DAY).unwrap();
        assert_eq!((week.lp, week.wins, week.losses), (90, 3, Some(0)));
        // За 2 дня: только последняя игра.
        assert_eq!(progress_since(&history, Queue::Solo, now - 2 * DAY).unwrap().lp, 70);
        // Flex: одна точка — сравнивать не с чем.
        assert_eq!(progress_since(&history, Queue::Flex, now - 7 * DAY), None);
        // Последнее изменение раньше периода — за период ничего.
        assert_eq!(progress_since(&history, Queue::Solo, now - DAY / 2), None);

        let steps = steps(&history, Queue::Solo);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].1.taken_at, now - DAY, "новые первыми");
    }

    #[test]
    fn lp_averages_count_only_single_games() {
        let step = |lp, wins, losses| Progress { lp, wins, losses };
        let steps = [
            step(21, 1, Some(0)),
            step(19, 1, None), // поражения скрыты, но победа одна
            step(-18, 0, Some(1)),
            step(41, 2, Some(0)), // две игры подряд — не учитываем
            step(-16, 0, Some(1)),
            step(-30, 0, None), // сколько поражений — неизвестно
        ];
        assert_eq!(steps[3].step_games(), StepGames::Several);
        assert_eq!(steps[5].step_games(), StepGames::Several);
        assert_eq!(lp_averages(&steps), (Some((20, 2)), Some((-17, 2))));
        assert_eq!(lp_averages(&[]), (None, None));
    }

    #[test]
    fn session_stops_at_a_long_break() {
        let now = 50 * DAY;
        let hour = 3600;
        let history = vec![
            point(Queue::Solo, now - 2 * DAY, gold(Division::Two, 50, 10, 10)),
            // Сессия: три игры с перерывами меньше трёх часов.
            point(Queue::Solo, now - 3 * hour, gold(Division::Two, 70, 11, 10)),
            point(Queue::Flex, now - 2 * hour, gold(Division::Four, 10, 3, 3)),
            point(Queue::Solo, now - hour, gold(Division::Two, 52, 11, 11)),
        ];
        let s = session(&history, &[], 0, now).unwrap();
        assert_eq!(s.started_at, now - 3 * hour);
        // Solo: от точки до сессии (50 LP) до последней (52 LP).
        assert_eq!(s.queues[0], solo(1, 1, Some(2)));
        // Flex: точка одна — сравнивать не с чем.
        assert_eq!(s.queues.len(), 1);
        assert_eq!((s.wins(), s.losses()), (1, 1));

        // Последняя игра давно — сессии нет.
        assert_eq!(session(&history, &[], 0, now + 4 * hour), None);
        // Истории до сессии нет: считаем от первой точки сессии.
        assert_eq!(session(&history[1..], &[], 0, now).unwrap().queues, [solo(0, 1, Some(-18))]);
    }

    fn solo(wins: u32, losses: u32, lp: Option<i32>) -> QueueResult {
        QueueResult { queue: Queue::Solo, wins, losses, lp }
    }

    /// Игра Solo/Duo из архива, которая шла полчаса.
    fn solo_game(ended_at: i64, win: bool) -> RankedGame {
        RankedGame { queue: Queue::Solo, started_at: ended_at - 1800, ended_at, win }
    }

    /// Программа была закрыта: ранг изменился сразу за все игры, но в сессию идут только
    /// сегодняшние. LP за них отдельно от вчерашних не посчитать.
    #[test]
    fn session_counts_only_its_own_games() {
        let now = 50 * DAY;
        let hour = 3600;
        let mut history = vec![
            point(Queue::Solo, now - 5 * DAY, gold(Division::Two, 50, 10, 10)),
            point(Queue::Solo, now - 60, gold(Division::One, 20, 14, 12)),
        ];
        let mut games: Vec<RankedGame> =
            [(30, true), (29, true), (28, false), (4, true), (2, true), (1, false)].map(|(h, win)| solo_game(now - h * hour, win)).into();
        let s = session(&history, &games, 0, now).unwrap();
        assert_eq!(s.queues, [solo(2, 1, None)]);
        assert_eq!(s.started_at, now - 4 * hour - 1800);
        // Следующую игру программа уже видела, но LP первых трёх так и неизвестны.
        history.push(point(Queue::Solo, now + hour, gold(Division::One, 40, 15, 12)));
        games.push(solo_game(now + hour - 60, true));
        assert_eq!(session(&history, &games, 0, now + hour).unwrap().queues, [solo(3, 1, None)]);
        // Прошло больше трёх часов — новая сессия, и её LP известны.
        let later = now + 6 * hour;
        history.push(point(Queue::Solo, later, gold(Division::One, 22, 15, 13)));
        games.push(solo_game(later - 60, false));
        assert_eq!(session(&history, &games, 0, later).unwrap().queues, [solo(0, 1, Some(-18))]);
        // Открыли программу, а играли вчера: сессии нет, хоть ранг и записан только что.
        assert_eq!(session(&history[..2], &games[..3], 0, now), None);
    }

    /// Ранг после игры уже новый, а в архиве её ещё нет: считаем по рангу, но не дважды.
    #[test]
    fn a_game_is_counted_once() {
        let now = 50 * DAY;
        let history = [
            point(Queue::Solo, now - DAY, gold(Division::Two, 50, 10, 10)),
            point(Queue::Solo, now - 3_600, gold(Division::Two, 70, 11, 10)),
        ];
        let expected = [solo(1, 0, Some(20))];
        assert_eq!(session(&history, &[], 0, now).unwrap().queues, expected);
        // Игра появилась в архиве. Часы компьютера чуть отстают — это та же самая игра.
        for ended_at in [now - 3_660, now - 3_400] {
            assert_eq!(session(&history, &[solo_game(ended_at, true)], 0, now).unwrap().queues, expected);
        }
        // Riot API ответил с опозданием: сначала прежним рангом, потом снова новым.
        let late = [
            history.to_vec(),
            vec![
                point(Queue::Solo, now - 3_500, gold(Division::Two, 50, 10, 10)),
                point(Queue::Solo, now - 3_000, gold(Division::Two, 70, 11, 10)),
            ],
        ]
        .concat();
        assert_eq!(session(&late, &[solo_game(now - 3_660, true)], 0, now).unwrap().queues, expected);
        // Игра уже в архиве, а ранг ещё прежний: LP покажем, когда он обновится.
        let games = [solo_game(now - 3_660, true), solo_game(now - 60, true)];
        assert_eq!(session(&history, &games, 0, now).unwrap().queues, [solo(2, 0, None)]);
    }

    /// Перерыв — от конца одной игры до начала следующей. Игры до того, как программа увидела
    /// аккаунт, в сессию не входят.
    #[test]
    fn session_breaks_and_first_sight() {
        let now = 50 * DAY;
        let first = solo_game(now - SESSION_GAP - 1800, true);
        let games = [first, solo_game(now, false)];
        assert_eq!(session(&[], &games, 0, now).unwrap().queues, [solo(1, 1, None)]);
        assert_eq!(session(&[], &games, first.ended_at, now).unwrap().queues, [solo(0, 1, None)]);
        let earlier = [solo_game(first.ended_at - 1, true), games[1]];
        assert_eq!(session(&[], &earlier, 0, now).unwrap().queues, [solo(0, 1, None)]);
    }

    /// Калибровка нового сезона сессию не портит: считаются игры после неё.
    #[test]
    fn session_skips_the_season_reset() {
        let now = 50 * DAY;
        let hour = 3600;
        let history = [
            point(Queue::Solo, now - DAY, platinum(35, 244, 239)),
            point(Queue::Solo, now - 2 * hour, iron(Division::Four, 0, 1, 0)),
            point(Queue::Solo, now - hour, iron(Division::Three, 10, 2, 0)),
        ];
        assert_eq!(session(&history, &[], 0, now).unwrap().queues, [solo(1, 0, Some(110))]);
        assert_eq!(session(&history[..2], &[], 0, now), None, "сыграна только калибровка");
        // Калибровочная игра есть в архиве: она идёт в счёт, но сколько LP дала, неизвестно.
        let games = [solo_game(now - 2 * hour - 60, true), solo_game(now - hour - 60, true)];
        assert_eq!(session(&history, &games, 0, now).unwrap().queues, [solo(2, 0, None)]);
    }
}
