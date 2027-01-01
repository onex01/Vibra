//! Кратковременный захват владения без спинлока на время ввода-вывода.
use super::FsError;
use spin::Mutex;

pub struct IoSlot<T>(pub(crate) Mutex<Option<T>>);

impl<T> IoSlot<T> {
    pub fn new(value: T) -> Self {
        Self(Mutex::new(Some(value)))
    }

    pub fn with<R>(&self, op: impl FnOnce(&mut T) -> Result<R, FsError>) -> Result<R, FsError> {
        // Повторный вход не должен крутиться в ожидании самого себя.
        let mut value = self.0.lock().take().ok_or(FsError::Busy)?;
        let result = op(&mut value);
        *self.0.lock() = Some(value);
        result
    }
}
