//! Decides what each hotkey or tray input means for the current dictation session.

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Session {
    #[default]
    Idle,
    /// Recording while the hold hotkey is down.
    Holding,
    /// Recording until the toggle hotkey is pressed again.
    Toggled,
    /// Recording stopped; waiting for the final transcript.
    Finishing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    HoldDown,
    HoldUp,
    Toggle,
    Cancel,
    Retry,
    /// Recording reached the 10-minute session cap.
    LimitReached,
    /// The transcription task finished, successfully or not.
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Start,
    Stop,
    Abort,
}

impl Session {
    pub fn handle(&mut self, input: Input) -> Option<Command> {
        use {Command as C, Input as I, Session as S};
        let (next, command) = match (*self, input) {
            (S::Idle, I::HoldDown) => (S::Holding, Some(C::Start)),
            (S::Idle, I::Toggle) => (S::Toggled, Some(C::Start)),
            // A retry from History keeps hotkeys from starting a dictation over it.
            (S::Idle, I::Retry) => (S::Finishing, None),
            (S::Holding, I::HoldUp)
            | (S::Toggled, I::Toggle)
            | (S::Holding | S::Toggled, I::LimitReached) => (S::Finishing, Some(C::Stop)),
            (S::Holding | S::Toggled | S::Finishing, I::Cancel) => (S::Idle, Some(C::Abort)),
            (_, I::Ended) => (S::Idle, None),
            (state, _) => (state, None),
        };
        *self = next;
        command
    }

    pub fn is_idle(self) -> bool {
        self == Session::Idle
    }
}

#[cfg(test)]
mod tests {
    use super::{Command as C, Input as I, Session as S};

    fn run(inputs: &[I]) -> (S, Vec<C>) {
        let mut session = S::default();
        let commands = inputs.iter().filter_map(|&i| session.handle(i)).collect();
        (session, commands)
    }

    #[test]
    fn hold_records_until_release() {
        assert_eq!(
            run(&[I::HoldDown, I::HoldUp, I::Ended]),
            (S::Idle, vec![C::Start, C::Stop])
        );
    }

    #[test]
    fn toggle_records_until_pressed_again() {
        assert_eq!(
            run(&[I::Toggle, I::Toggle]),
            (S::Finishing, vec![C::Start, C::Stop])
        );
    }

    #[test]
    fn other_hotkey_is_ignored_while_recording() {
        assert_eq!(
            run(&[I::Toggle, I::HoldDown, I::HoldUp]),
            (S::Toggled, vec![C::Start])
        );
        assert_eq!(run(&[I::HoldDown, I::Toggle]), (S::Holding, vec![C::Start]));
    }

    #[test]
    fn cancel_aborts_recording_and_finishing() {
        assert_eq!(
            run(&[I::HoldDown, I::Cancel]),
            (S::Idle, vec![C::Start, C::Abort])
        );
        assert_eq!(
            run(&[I::HoldDown, I::HoldUp, I::Cancel]),
            (S::Idle, vec![C::Start, C::Stop, C::Abort])
        );
    }

    #[test]
    fn release_after_cancel_does_nothing() {
        assert_eq!(
            run(&[I::HoldDown, I::Cancel, I::HoldUp]),
            (S::Idle, vec![C::Start, C::Abort])
        );
    }

    #[test]
    fn busy_session_ignores_new_starts() {
        assert_eq!(
            run(&[I::HoldDown, I::HoldUp, I::HoldDown, I::Toggle, I::Retry]),
            (S::Finishing, vec![C::Start, C::Stop])
        );
    }

    #[test]
    fn failure_while_recording_ends_session() {
        assert_eq!(run(&[I::Toggle, I::Ended]), (S::Idle, vec![C::Start]));
    }

    #[test]
    fn retry_holds_off_new_dictations_until_it_ends() {
        assert_eq!(run(&[I::Retry, I::HoldDown]), (S::Finishing, vec![]));
        assert_eq!(
            run(&[I::Retry, I::Ended, I::HoldDown]),
            (S::Holding, vec![C::Start])
        );
    }

    #[test]
    fn limit_reached_stops_recording_and_finishes_on_ended() {
        assert_eq!(
            run(&[I::HoldDown, I::LimitReached]),
            (S::Finishing, vec![C::Start, C::Stop])
        );
        assert_eq!(
            run(&[I::Toggle, I::LimitReached, I::Ended]),
            (S::Idle, vec![C::Start, C::Stop])
        );
        // Ignored once already finishing or idle.
        assert_eq!(
            run(&[I::HoldDown, I::HoldUp, I::LimitReached]),
            (S::Finishing, vec![C::Start, C::Stop])
        );
        assert_eq!(run(&[I::LimitReached]), (S::Idle, vec![]));
    }
}
