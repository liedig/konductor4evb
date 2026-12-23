pub mod command_time;
pub mod converge;
pub mod rematerialize;
pub mod sdk;

pub use command_time::{command_time, CommandTime, StateCommandTime};
pub use rematerialize::{MaterializeStatus, RematerializeRequest, RematerializedStatus, Rematerializer};

/// The observable result of reconciling one subscription environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionOutcome {
    /// Stored desired state, current coverage, and the rule agree.
    Converged { enabled: bool },
    /// A newer command owns the fence; the stored effective state was applied.
    Superseded { enabled: bool },
    /// An enable lacked coverage; the stored effective state was applied.
    NotEntitled { enabled: bool },
    /// Materialize finished without making the environment ACTIVE.
    Rematerialized { status: RematerializedStatus },
    /// An environment without a rule recorded only its desired state.
    Recorded { enabled: bool },
}
