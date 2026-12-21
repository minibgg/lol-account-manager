//! Действия над аккаунтом и эмблема ранга.
//!
//! Раньше здесь жила карточка аккаунта для списка; её заменил терминальный интерфейс
//! (ui/terminal.rs). Остались общие части: [`CardAction`] — что сделать с аккаунтом
//! (решает окно, app.rs), и [`emblem`] — эмблема ранга для «после игры» и «История ранга».

use eframe::egui::{self, Color32, Sense, Vec2};

use crate::history::Queue;
use crate::images::ImageKey;
use crate::messages::CredentialKind;
use crate::riot::Tier;
use crate::ui::image_store::ImageStore;

/// Что сделать с аккаунтом.
pub enum CardAction {
    Refresh,
    Copy(CredentialKind),
    /// «Войти»: логин в буфер + запустить Riot Client.
    StartLogin,
    /// Вторая половина «Войти»: пароль в буфер.
    FinishLogin,
    Edit,
    Delete,
    /// Открыть подробности игры (id игры).
    OpenMatch(String),
    /// Окно «История ранга» этой очереди.
    OpenHistory(Queue),
}

/// Эмблема ранга. `has_data: false` — данных ещё нет (эмблема бледная).
pub fn emblem(ui: &mut egui::Ui, images: &ImageStore, tier: Option<Tier>, has_data: bool, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if let Some(image) = images.get(ImageKey::Emblem(tier)) {
        // Без ранга и без данных — эмблема бледная.
        let image = match (has_data, tier) {
            (false, _) => image.tint(Color32::from_white_alpha(50)),
            (true, None) => image.tint(Color32::from_white_alpha(110)),
            (true, Some(_)) => image,
        };
        image.paint_at(ui, rect);
    }
}
