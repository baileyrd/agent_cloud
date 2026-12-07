//! Pure domain logic for agent-cloud. No I/O, no framework types.

pub mod allowlist;
pub mod backup;
pub mod capacity;
pub mod changes;
pub mod checkpoint;
pub mod egress;
pub mod health;
pub mod id;
pub mod image;
pub mod job;
pub mod lifecycle;
pub mod limits;
pub mod memory;
pub mod schedule;
pub mod state;
pub mod tune;
pub mod witness;

pub use allowlist::{Allowlist, AllowlistError};
pub use backup::BackupId;
pub use capacity::{GuestMemory, Shortfall};
pub use checkpoint::{Checkpoint, CheckpointId, Label, Refusal, Volume};
pub use egress::{Attachment, ProfileName};
pub use id::{AgentId, IdError};
pub use image::ImageRef;
pub use job::{Job, JobEvent, JobId, JobInputError, JobState, JobTransitionError};
pub use lifecycle::{Command, State, TransitionError};
pub use limits::{AgentLimits, Cpus};
