//! Decides what happens to the windows after the screens wake while the countdown is on.

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    /// Not a wake: each window goes back to the monitor it was on before.
    PutBack,
    /// Everything is in place; watch for late moves by Windows.
    Watch,
    /// Show the countdown.
    Ask,
    /// The countdown already ran: move to the rules' monitors without asking again.
    Move,
    Nothing,
}

#[derive(Clone, Copy, PartialEq, Default)]
enum Phase {
    #[default]
    Idle,
    Checking,
    Counting,
    Moved,
    Cancelled,
}

#[derive(Default)]
pub struct Wake {
    phase: Phase,
    /// The lock screen was up at the last settle.
    locked: bool,
}

impl Wake {
    pub fn begin(&mut self) {
        *self = Wake { phase: Phase::Checking, locked: false };
    }

    /// The monitors have been quiet for a moment. `away`: a window is off its rule's monitor.
    pub fn settled(&mut self, away: bool, locked: bool) -> Action {
        self.locked = locked;
        match self.phase {
            Phase::Idle => Action::PutBack,
            Phase::Checking if locked => Action::Nothing,
            Phase::Checking if away => {
                self.phase = Phase::Counting;
                Action::Ask
            }
            Phase::Checking => Action::Watch,
            Phase::Moved => Action::Move,
            Phase::Counting | Phase::Cancelled => Action::Nothing,
        }
    }

    fn answer(&mut self, next: Phase) -> bool {
        let counting = self.phase == Phase::Counting;
        if counting {
            self.phase = next;
        }
        counting
    }

    /// The time is up; false when there was no countdown to finish.
    pub fn finished(&mut self) -> bool {
        self.answer(Phase::Moved)
    }

    /// The user cancelled; false when there was no countdown to cancel.
    pub fn cancelled(&mut self) -> bool {
        self.answer(Phase::Cancelled)
    }

    pub fn stop(&mut self) {
        self.phase = Phase::Idle;
    }

    /// True when the windows should be looked at once more.
    pub fn watch_ended(&mut self, away: bool) -> bool {
        match self.phase {
            Phase::Counting => false,
            Phase::Cancelled => {
                self.stop();
                false
            }
            Phase::Checking if self.locked => away,
            _ => {
                if !away {
                    self.stop();
                }
                away
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.phase == Phase::Cancelled
    }

    pub fn active(&self) -> bool {
        self.phase != Phase::Idle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_wake_windows_are_put_back_as_before() {
        assert_eq!(Wake::default().settled(true, false), Action::PutBack);
    }

    #[test]
    fn late_drift_asks_once_then_moves_silently() {
        let mut wake = Wake::default();
        wake.begin();
        assert_eq!(wake.settled(false, false), Action::Watch);
        assert_eq!(wake.settled(true, false), Action::Ask);
        assert_eq!(wake.settled(true, false), Action::Nothing);
        assert!(wake.finished());
        assert_eq!(wake.settled(true, false), Action::Move);
        assert!(!wake.watch_ended(false));
        assert_eq!(wake.settled(true, false), Action::PutBack);
    }

    #[test]
    fn nothing_moves_after_a_cancel_until_the_watch_ends() {
        let mut wake = Wake::default();
        wake.begin();
        wake.settled(true, false);
        assert!(wake.cancelled());
        assert_eq!(wake.settled(true, false), Action::Nothing);
        assert!(!wake.watch_ended(true));
        assert!(!wake.active());
    }

    #[test]
    fn waits_for_the_unlock() {
        let mut wake = Wake::default();
        wake.begin();
        assert_eq!(wake.settled(true, true), Action::Nothing);
        wake.watch_ended(false);
        assert_eq!(wake.settled(true, false), Action::Ask);
    }

    #[test]
    fn a_watch_that_ends_while_counting_changes_nothing() {
        let mut wake = Wake::default();
        wake.begin();
        wake.settled(true, false);
        assert!(!wake.watch_ended(true));
        assert!(wake.finished());
    }

    #[test]
    fn stopped_or_repeated_answers_are_ignored() {
        let mut wake = Wake::default();
        wake.begin();
        wake.settled(true, false);
        wake.stop();
        assert!(!wake.finished() && !wake.cancelled());
    }
}
