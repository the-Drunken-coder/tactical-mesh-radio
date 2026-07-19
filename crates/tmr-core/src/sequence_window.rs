#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SequenceWindow {
    initialized: bool,
    newest: u32,
    seen: u64,
}

impl SequenceWindow {
    pub fn accept(&mut self, sequence: u32) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.newest = sequence;
            self.seen = 1;
            return true;
        }
        if sequence == self.newest {
            return false;
        }

        let forward = sequence.wrapping_sub(self.newest);
        if forward < 0x8000_0000 {
            self.seen = if forward >= 64 {
                1
            } else {
                (self.seen << forward) | 1
            };
            self.newest = sequence;
            return true;
        }

        let behind = self.newest.wrapping_sub(sequence);
        if behind >= 64 {
            return false;
        }
        let mask = 1_u64 << behind;
        if self.seen & mask != 0 {
            return false;
        }
        self.seen |= mask;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::SequenceWindow;

    #[test]
    fn accepts_reordering_once_and_rejects_old_values() {
        let mut window = SequenceWindow::default();
        assert!(window.accept(10));
        assert!(!window.accept(10));
        assert!(window.accept(12));
        assert!(window.accept(11));
        assert!(!window.accept(11));
        assert!(!window.accept(12_u32.wrapping_sub(64)));
    }

    #[test]
    fn handles_sequence_wrap() {
        let mut window = SequenceWindow::default();
        assert!(window.accept(u32::MAX));
        assert!(window.accept(0));
        assert!(!window.accept(u32::MAX));
    }
}
