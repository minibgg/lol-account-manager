//! Галочка в настройках, за которой стоит что-то от Windows: значок в трее, сочетание клавиш.
//!
//! Получить это удаётся не всегда: сочетание занято другой программой, панель задач после
//! входа в систему ещё не готова. Сам выбор пользователя при этом не теряется: галочка
//! остаётся, в настройках видна причина, а при следующем запуске программа попробует снова.

use crate::error::{AppError, AppResult};

/// Галочка и то, что за ней стоит.
#[derive(Debug)]
pub enum Switch<T> {
    Off,
    /// Включено и работает. Значение удалили (drop) — значок исчез, сочетание свободно.
    On(T),
    /// Включено, но сейчас не работает.
    Failed(AppError),
}

impl<T> Switch<T> {
    /// `create` вызывается, только если галочка включена.
    pub fn new(wanted: bool, create: impl FnOnce() -> AppResult<T>) -> Self {
        if !wanted {
            return Self::Off;
        }
        match create() {
            Ok(value) => Self::On(value),
            Err(error) => Self::Failed(error),
        }
    }

    /// Стоит ли галочка — это и сохраняем между запусками.
    pub fn wanted(&self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Рабочее значение; `None` — выключено или не получилось.
    pub fn get(&self) -> Option<&T> {
        match self {
            Self::On(value) => Some(value),
            _ => None,
        }
    }

    /// Почему включённое не работает — строка для настроек.
    pub fn problem(&self) -> Option<String> {
        let reason = match self {
            // Отказала Windows, а не сама программа: слова «Внутренняя ошибка» здесь лишние.
            Self::Failed(AppError::Internal(reason)) => reason.clone(),
            Self::Failed(error) => error.to_string(),
            _ => return None,
        };
        Some(format!("Не работает: {reason}. Галочка остаётся: при следующем запуске программа попробует снова."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Не получилось — галочка всё равно стоит, поэтому и сохранится «включено».
    #[test]
    fn failure_keeps_the_choice() {
        let busy = AppError::Internal("сочетание занято".into());
        let switch: Switch<&str> = Switch::new(true, || Err(busy));
        assert!(switch.wanted());
        assert_eq!(switch.get(), None);
        // Причина — для пользователя: это ответ Windows, а не «Внутренняя ошибка» программы.
        let problem = "Не работает: сочетание занято. Галочка остаётся: при следующем запуске программа попробует снова.";
        assert_eq!(switch.problem().as_deref(), Some(problem));
    }

    #[test]
    fn working_and_switched_off() {
        let on = Switch::new(true, || Ok("значок"));
        assert!(on.wanted());
        assert_eq!((on.get(), on.problem()), (Some(&"значок"), None));
        let off: Switch<&str> = Switch::new(false, || panic!("выключено — создавать нечего"));
        assert!(!off.wanted());
        assert_eq!((off.get(), off.problem()), (None, None));
    }
}
