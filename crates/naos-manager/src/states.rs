//! Which request the manager takes in which state.
//!
//! The manager's states are the VMM's words with one difference in
//! meaning: to the manager a VM that is `created` or `stopped` has no
//! process. So this table is not the VMM's ([`State::after`]): here a
//! stopped VM can be started, because a start is always a new process.

use naos_api::protocol::State;

/// What can be asked of a VM that exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Start a VMM for it.
    Start,
    /// End its VMM.
    Stop,
    /// Stop the guest and start it again, in the same VMM.
    Reboot,
    /// Stop the guest where it is.
    Pause,
    /// Let a paused guest go on.
    Resume,
    /// Forget the VM.
    Delete,
}

impl Action {
    /// Every action.
    pub const ALL: [Self; 6] = [
        Self::Start,
        Self::Stop,
        Self::Reboot,
        Self::Pause,
        Self::Resume,
        Self::Delete,
    ];

    /// The states a VM can be in for this to be asked of it.
    #[must_use]
    pub const fn allowed_in(self) -> &'static [State] {
        match self {
            Self::Start | Self::Delete => &[State::Created, State::Stopped],
            Self::Stop | Self::Reboot => &[State::Running, State::Paused],
            Self::Pause => &[State::Running],
            Self::Resume => &[State::Paused],
        }
    }

    /// Whether this can be asked of a VM in `state`.
    ///
    /// # Errors
    ///
    /// It cannot. The error is the reason, as a client is told it.
    pub fn check(self, state: State) -> Result<(), String> {
        if self.allowed_in().contains(&state) {
            Ok(())
        } else {
            Err(format!("the VM is {}", name(state)))
        }
    }
}

/// A state's name, as it is on the wire.
#[must_use]
pub const fn name(state: State) -> &'static str {
    match state {
        State::Empty => "empty",
        State::Creating => "creating",
        State::Created => "created",
        State::Starting => "starting",
        State::Running => "running",
        State::Paused => "paused",
        State::Stopping => "stopping",
        State::Stopped => "stopped",
        State::Deleting => "deleting",
        State::Deleted => "deleted",
    }
}

/// Whether a VM in `state` has a VMM process, or may have.
#[must_use]
pub const fn has_process(state: State) -> bool {
    matches!(
        state,
        State::Starting | State::Running | State::Paused | State::Stopping
    )
}

#[cfg(test)]
mod tests {
    use naos_api::protocol::State;

    use super::{Action, has_process, name};

    const STATES: [State; 10] = [
        State::Empty,
        State::Creating,
        State::Created,
        State::Starting,
        State::Running,
        State::Paused,
        State::Stopping,
        State::Stopped,
        State::Deleting,
        State::Deleted,
    ];

    // The table of the design, written out: every action in every state.
    #[test]
    fn every_action_in_every_state() {
        use Action::{Delete, Pause, Reboot, Resume, Start, Stop};
        use State::{Created, Paused, Running, Stopped};
        let allowed = [
            (Start, Created),
            (Start, Stopped),
            (Stop, Running),
            (Stop, Paused),
            (Reboot, Running),
            (Reboot, Paused),
            (Pause, Running),
            (Resume, Paused),
            (Delete, Created),
            (Delete, Stopped),
        ];
        let mut seen = 0;
        for action in Action::ALL {
            for state in STATES {
                let expected = if allowed.contains(&(action, state)) {
                    seen += 1;
                    Ok(())
                } else {
                    Err(format!("the VM is {}", name(state)))
                };
                assert_eq!(action.check(state), expected, "{action:?} when {state:?}");
            }
        }
        assert_eq!(seen, allowed.len());
    }

    #[test]
    fn a_state_is_named_as_it_is_on_the_wire() {
        for state in STATES {
            let wire = serde_json::to_string(&state).unwrap();
            assert_eq!(wire, format!("{:?}", name(state)));
        }
    }

    #[test]
    fn a_vm_has_a_process_from_starting_to_stopping() {
        let with: Vec<State> = STATES
            .into_iter()
            .filter(|state| has_process(*state))
            .collect();
        assert_eq!(
            with,
            [
                State::Starting,
                State::Running,
                State::Paused,
                State::Stopping
            ]
        );
    }
}
