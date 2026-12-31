//! Short ownership handoff for polling USB hosts. Never wait on MMIO under a spin lock.
use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};
use spin::Mutex;

pub(super) struct Controllers<T>(Mutex<Option<Vec<T>>>);

impl<T> Controllers<T> {
    pub const fn new() -> Self {
        Self(Mutex::new(Some(Vec::new())))
    }

    // None means an operation is in progress, not an empty device inventory.
    pub fn take(&self) -> Option<Operation<'_, T>> {
        let items = self.0.try_lock()?.take()?;
        Some(Operation { owner: self, items })
    }
}

pub(super) struct Operation<'a, T> {
    owner: &'a Controllers<T>,
    items: Vec<T>,
}

impl<T> Deref for Operation<'_, T> {
    type Target = Vec<T>;
    fn deref(&self) -> &Self::Target { &self.items }
}
impl<T> DerefMut for Operation<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target { &mut self.items }
}
impl<T> Drop for Operation<'_, T> {
    fn drop(&mut self) {
        *self.owner.0.lock() = Some(core::mem::take(&mut self.items));
    }
}

#[cfg(test)]
#[test]
fn nested_poll_defers_without_holding_lock_or_losing_inventory() {
    let hosts = Controllers::new();
    {
        let mut active = hosts.take().unwrap();
        active.push(17);
        assert!(hosts.0.try_lock().is_some());
        assert!(hosts.take().is_none());
    }
    assert_eq!(hosts.take().unwrap().as_slice(), &[17]);
}
