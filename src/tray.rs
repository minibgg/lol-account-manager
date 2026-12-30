//! Значок в трее (область уведомлений Windows, рядом с часами).
//!
//! Когда включено «при закрытии сворачивать в трей», крестик не завершает программу,
//! а прячет окно: значок остаётся в трее. Щелчок по значку возвращает окно, правая
//! кнопка открывает меню «Открыть / Выход».
//!
//! Значок создаёт и обслуживает crate `tray-icon`. Его события приходят в главный поток
//! вне кадра egui, поэтому мы складываем их в канал и будим окно (`request_repaint`),
//! а приложение забирает их в начале кадра ([`Tray::poll`]).

/// Что нажали в трее.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// Щелчок по значку или пункт «Открыть».
    Show,
    /// Пункт «Выход».
    Quit,
}

/// Есть ли на этой системе трей (у нас — только Windows).
pub fn is_supported() -> bool {
    cfg!(windows)
}

#[cfg(windows)]
mod imp {
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Mutex, Once, PoisonError};

    use eframe::egui;
    use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

    use super::TrayAction;
    use crate::error::{AppError, AppResult};

    /// Сторона значка в пикселях (Windows сама уменьшит до 16–24 под масштаб экрана).
    const ICON_SIZE: u32 = 32;

    pub struct Tray {
        /// Пока это значение живо, значок виден. Удалили (drop) — значок исчез.
        _icon: TrayIcon,
        actions: Receiver<TrayAction>,
    }

    /// Кому сообщать о нажатиях: канал и пункты меню нынешнего значка.
    struct Listener {
        show: MenuId,
        quit: MenuId,
        actions: Sender<TrayAction>,
        ctx: egui::Context,
    }

    /// Обработчики событий `tray-icon` принимает только один раз за время работы программы, а
    /// значок можно выключить и включить снова. Поэтому обработчики — общие, а слушатель меняется.
    static LISTENER: Mutex<Option<Listener>> = Mutex::new(None);
    static HANDLERS: Once = Once::new();

    /// Сообщить нынешнему значку и разбудить окно, даже если оно спрятано.
    fn tell(action: impl FnOnce(&Listener) -> Option<TrayAction>) {
        let listener = LISTENER.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(listener) = listener.as_ref()
            && let Some(action) = action(listener)
        {
            let _ = listener.actions.send(action);
            listener.ctx.request_repaint();
        }
    }

    fn install_handlers() {
        MenuEvent::set_event_handler(Some(|event: MenuEvent| {
            tell(|listener| {
                if event.id == listener.show {
                    Some(TrayAction::Show)
                } else if event.id == listener.quit {
                    Some(TrayAction::Quit)
                } else {
                    None
                }
            });
        }));
        TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
            // Отпустили левую кнопку на значке.
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                tell(|_| Some(TrayAction::Show));
            }
        }));
    }

    fn tray_error(e: impl std::fmt::Display) -> AppError {
        AppError::Internal(format!("значок в трее: {e}"))
    }

    fn icon() -> AppResult<Icon> {
        let image = image::load_from_memory(include_bytes!("../assets/icon.png"))
            .map_err(tray_error)?
            .resize(ICON_SIZE, ICON_SIZE, image::imageops::FilterType::Lanczos3)
            .into_rgba8();
        let (width, height) = image.dimensions();
        Icon::from_rgba(image.into_raw(), width, height).map_err(tray_error)
    }

    impl Tray {
        /// Создаёт значок. Вызывать из главного потока (там, где окно).
        pub fn new(ctx: egui::Context) -> AppResult<Self> {
            let show = MenuItem::new("Открыть", true, None);
            let quit = MenuItem::new("Выход", true, None);
            let menu = Menu::new();
            menu.append_items(&[&show, &PredefinedMenuItem::separator(), &quit])
                .map_err(tray_error)?;

            let tray = TrayIconBuilder::new()
                .with_tooltip("LoL Account Manager")
                .with_icon(icon()?)
                .with_menu(Box::new(menu))
                // Левая кнопка — показать окно, меню только по правой.
                .with_menu_on_left_click(false)
                .build()
                .map_err(tray_error)?;

            // Канал: обработчики событий кладут действия, приложение их забирает.
            let (sender, actions) = mpsc::channel();
            let listener = Listener { show: show.id().clone(), quit: quit.id().clone(), actions: sender, ctx };
            *LISTENER.lock().unwrap_or_else(PoisonError::into_inner) = Some(listener);
            HANDLERS.call_once(install_handlers);
            Ok(Self { _icon: tray, actions })
        }

        /// Следующее нажатие в трее, если было.
        pub fn poll(&self) -> Option<TrayAction> {
            self.actions.try_recv().ok()
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use eframe::egui;

    use super::TrayAction;
    use crate::error::{AppError, AppResult};

    /// На других системах значка нет: создать его нельзя.
    pub struct Tray;

    impl Tray {
        pub fn new(_ctx: egui::Context) -> AppResult<Self> {
            Err(AppError::Internal("значок в трее есть только в Windows".into()))
        }

        pub fn poll(&self) -> Option<TrayAction> {
            None
        }
    }
}

pub use imp::Tray;
