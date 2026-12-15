//! Ограничение ожидания даже до запуска часов или при остановке счётчика.
pub struct Deadline {
    start: u64,
    duration: u64,
    last: u64,
    remaining: u32,
    stall_limit: u32,
}

impl Deadline {
    pub fn new(start: u64, duration: u64, stall_limit: u32) -> Self {
        Self { start, duration, last: start, remaining: stall_limit, stall_limit }
    }

    /// Все три значения времени должны быть в единицах одного счётчика.
    pub fn expired_at(&mut self, now: u64) -> bool {
        if now < self.last || now - self.start >= self.duration || self.remaining == 0 {
            return true;
        }
        if now == self.last {
            self.remaining -= 1;
        } else {
            self.remaining = self.stall_limit;
            self.last = now;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::Deadline;

    #[test]
    fn stopped_before_or_during_wait() {
        for start in [0, 17, u64::MAX - 4] {
            let mut d = Deadline::new(start, 1000, 3);
            assert!(!d.expired_at(start));
            assert!(!d.expired_at(start + 1)); // продвижение, затем три опроса без него
            for _ in 0..3 { assert!(!d.expired_at(start + 1)); }
            assert!(d.expired_at(start + 1));
        }
        let mut frozen = Deadline::new(0, 2000, 8);
        assert_eq!((0..20).find(|_| frozen.expired_at(0)), Some(8));
    }

    #[test]
    fn ticking_clock_does_not_consume_stall_budget() {
        let mut d = Deadline::new(100, 500, 2);
        for now in 101..600 {
            assert!(!d.expired_at(now));
            assert!(!d.expired_at(now));
        }
        assert!(d.expired_at(600));
        assert!(Deadline::new(3, 0, 2).expired_at(3));
        assert!(Deadline::new(10, 50, 2).expired_at(9));
    }
}
