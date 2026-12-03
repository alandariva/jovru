//! Following a Databricks classic cluster the user started or stopped from a
//! query tab (D-0005): the state is read again every [`POLL_EVERY`] until
//! it runs or is stopped. Nothing here starts or stops a cluster; only the
//! user's click does. GPUI-free, so the rules are tested without a window.
use crate::drivers::databricks::ClusterState;
use std::time::Duration;

/// How often the state is read while the cluster is starting or stopping.
pub const POLL_EVERY: Duration = Duration::from_secs(30);

/// How long a start or a stop is followed before the tab stops reading.
/// Databricks takes minutes; this only ends a watch that never settles.
pub const WATCH_LIMIT: Duration = Duration::from_secs(60 * 60);

/// What the user asked the cluster to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goal {
    Start,
    Stop,
}

/// What follows a state read during a start or a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Not there yet: read again after [`POLL_EVERY`].
    Wait,
    /// The cluster runs (start) or is stopped (stop).
    Reached,
    /// A start ended with the cluster stopped: Databricks gave up on it, or
    /// someone stopped it meanwhile.
    Failed,
    /// [`WATCH_LIMIT`] passed without either.
    GaveUp,
}

/// The step after reading `state`, `elapsed` after the user's click.
pub fn step(goal: Goal, state: ClusterState, elapsed: Duration) -> Step {
    let reached = match goal {
        Goal::Start => state.is_running(),
        Goal::Stop => state.is_stopped(),
    };
    if reached {
        Step::Reached
    } else if goal == Goal::Start && state.is_stopped() {
        Step::Failed
    } else if elapsed >= WATCH_LIMIT {
        Step::GaveUp
    } else {
        Step::Wait
    }
}

/// Whether the button offers to start (`Start`), to stop (`Stop`), or
/// nothing while the cluster is changing or its state is not known.
pub fn offer(state: ClusterState) -> Option<Goal> {
    if state.is_stopped() {
        Some(Goal::Start)
    } else if state.is_running() || state == ClusterState::Pending {
        Some(Goal::Stop)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ClusterState as S;

    const NOW: Duration = Duration::from_secs(30);

    #[test]
    fn a_start_is_followed_until_the_cluster_runs() {
        assert_eq!(step(Goal::Start, S::Pending, NOW), Step::Wait);
        assert_eq!(step(Goal::Start, S::Restarting, NOW), Step::Wait);
        assert_eq!(step(Goal::Start, S::Unknown, NOW), Step::Wait);
        assert_eq!(step(Goal::Start, S::Running, NOW), Step::Reached);
        assert_eq!(step(Goal::Start, S::Resizing, NOW), Step::Reached);
        assert_eq!(step(Goal::Start, S::Terminating, NOW), Step::Wait);
        assert_eq!(step(Goal::Start, S::Terminated, NOW), Step::Failed);
        assert_eq!(step(Goal::Start, S::Error, NOW), Step::Failed);
    }

    #[test]
    fn a_stop_is_followed_until_the_cluster_is_stopped() {
        assert_eq!(step(Goal::Stop, S::Running, NOW), Step::Wait);
        assert_eq!(step(Goal::Stop, S::Terminating, NOW), Step::Wait);
        assert_eq!(step(Goal::Stop, S::Terminated, NOW), Step::Reached);
        assert_eq!(step(Goal::Stop, S::Error, NOW), Step::Reached);
    }

    #[test]
    fn a_watch_that_never_settles_ends_at_the_limit() {
        assert_eq!(step(Goal::Start, S::Pending, WATCH_LIMIT), Step::GaveUp);
        assert_eq!(step(Goal::Stop, S::Terminating, WATCH_LIMIT), Step::GaveUp);
        // Reaching the goal still counts at the limit.
        assert_eq!(step(Goal::Start, S::Running, WATCH_LIMIT), Step::Reached);
        assert_eq!(POLL_EVERY, Duration::from_secs(30));
    }

    #[test]
    fn the_button_offers_what_the_state_allows() {
        assert_eq!(offer(S::Terminated), Some(Goal::Start));
        assert_eq!(offer(S::Error), Some(Goal::Start));
        assert_eq!(offer(S::Running), Some(Goal::Stop));
        assert_eq!(offer(S::Resizing), Some(Goal::Stop));
        assert_eq!(offer(S::Pending), Some(Goal::Stop));
        assert_eq!(offer(S::Restarting), None);
        assert_eq!(offer(S::Terminating), None);
        assert_eq!(offer(S::Unknown), None);
    }
}
