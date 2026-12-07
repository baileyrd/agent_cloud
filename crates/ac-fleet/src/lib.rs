//! Applies the lifecycle state machine through the ports. Pure orchestration:
//! every check happens before any side effect, so an illegal request never
//! reaches the runtime. With [`Fleet::with_admission`], a create or resume is also refused when
//! its guest would not fit `/dev/shm` ([`ac_domain::capacity::admit`]). With
//! [`Fleet::with_egress`], every boot gets a new proxy credential (ADR-016): issued before the VM
//! starts (a failure to store it fails the boot), revoked before it stops and whenever a start
//! fails, forgotten on purge, and swept by the reconcile for agents without a VM. With
//! [`Fleet::with_snapshots`], workspaces can be checkpointed, restored and forked (ADR-018), and a
//! purge deletes the agent's checkpoints too. With [`Fleet::with_images`], an agent's image is
//! recorded at create and reused by every resume and fork (card #1627); a purge forgets it.
//!
//! A create can run in three steps so the slow VM boot needs no lock: [`Fleet::reserve`] (checks,
//! admission, credential, record `Creating`), [`Reserved::boot`] (the runtime alone), and
//! [`Fleet::commit`]. A reservation is `Creating`, which admission already counts, so concurrent
//! creates cannot over-admit.

use std::fmt;
use std::sync::Arc;

use ac_domain::checkpoint::{self, Op};
use ac_domain::memory::Ceiling;
use ac_domain::{
    capacity, AgentId, Checkpoint, CheckpointId, Command, ImageRef, Label, ProfileName, Refusal,
    Shortfall, State, TransitionError,
};
use ac_ports::{
    Boot, Capacity, Egress, Images, MemorySizes, PortError, Runtime, SessionStore, Snapshots,
};

/// Why a fleet operation failed.
#[derive(Debug)]
pub enum FleetError {
    /// `create` for an id that already has a record.
    AlreadyExists(AgentId),
    /// Operation on an id with no record.
    NotFound(AgentId),
    /// The lifecycle forbids this command now.
    Illegal(TransitionError),
    /// Its guest would not fit `/dev/shm`; nothing was changed.
    NoCapacity(Shortfall),
    /// A workspace operation is not allowed now (ADR-018); nothing was changed.
    Refused(Refusal),
    /// The agent has no checkpoint with this id.
    NoCheckpoint(AgentId, CheckpointId),
    /// The fleet was built without [`Fleet::with_snapshots`].
    SnapshotsOff,
    /// A create named an image, but the fleet was built without [`Fleet::with_images`].
    ImagesOff,
    /// A create named a guest size, but the fleet was built without [`Fleet::with_memory_sizes`].
    SizesOff,
    /// An agent's guest size cannot boot on this host's Kata configuration ([`Ceiling`]);
    /// nothing was changed.
    SizeUnsupported(AgentId, u64, String),
    /// The runtime or store failed; state is left as last persisted.
    Port(PortError),
}

impl fmt::Display for FleetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyExists(id) => write!(f, "agent {id} already exists"),
            Self::NotFound(id) => write!(f, "agent {id} not found"),
            Self::Illegal(e) => e.fmt(f),
            Self::NoCapacity(e) => e.fmt(f),
            Self::Refused(e) => e.fmt(f),
            Self::NoCheckpoint(id, cp) => write!(f, "agent {id} has no checkpoint {cp}"),
            Self::SnapshotsOff => f.write_str("checkpoints are off"),
            Self::ImagesOff => f.write_str("per-agent images are off"),
            Self::SizesOff => f.write_str("per-agent memory sizes are off"),
            Self::SizeUnsupported(id, mib, why) => {
                write!(f, "agent {id}'s guest of {mib} MiB cannot boot here: {why}")
            }
            Self::Port(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FleetError {}

impl From<PortError> for FleetError {
    fn from(e: PortError) -> Self {
        Self::Port(e)
    }
}

impl From<Refusal> for FleetError {
    fn from(e: Refusal) -> Self {
        Self::Refused(e)
    }
}

impl From<TransitionError> for FleetError {
    fn from(e: TransitionError) -> Self {
        Self::Illegal(e)
    }
}

/// Admission against `/dev/shm`: where to read it, and the margin to keep free.
struct Admission {
    capacity: Box<dyn Capacity + Send>,
    margin_mib: u64,
}

/// Workspace snapshots, and how many checkpoints each agent may keep.
struct Snapshotting {
    port: Arc<dyn Snapshots + Send + Sync>,
    max: usize,
}

/// What admission sees now (`GET /api/v1/capacity`), in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    /// `/dev/shm` size.
    pub shm_total_mib: u64,
    /// `/dev/shm` free.
    pub shm_free_mib: u64,
    /// Configured memory of one default-sized guest.
    pub guest_mib: u64,
    /// Agents running or being created.
    pub running_agents: u64,
    /// Their guests, each at its recorded size or the default (ADR-033).
    pub committed_mib: u64,
    /// How many more guests would be admitted now.
    pub max_more_agents: u64,
    /// The margin kept free.
    pub margin_mib: u64,
}

/// A create that passed its checks and was recorded `Creating`, with its credential issued. Boot
/// it with [`Self::boot`] (no fleet borrow needed, so no lock), then hand the outcome to
/// [`Fleet::commit`]. Dropping it uncommitted leaves the agent `Creating`, as a failed boot does.
#[must_use = "a reservation must be booted and committed"]
pub struct Reserved<R> {
    id: AgentId,
    boot: Boot,
    runtime: Arc<R>,
}

impl<R> Reserved<R> {
    /// The agent being created.
    pub fn id(&self) -> &AgentId {
        &self.id
    }
}

impl<R: Runtime> Reserved<R> {
    /// Provision and start the VM: the slow part of a create.
    pub fn boot(&self) -> Result<(), PortError> {
        self.runtime.create(&self.id, &self.boot)
    }
}

/// What a new agent boots as: its image and guest size (`None`: the defaults). Recorded at
/// create and reused by every resume and fork.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shape {
    /// The image (card #1627); `None`: the runtime's default.
    pub image: Option<ImageRef>,
    /// The guest size in MiB (ADR-033); `None`: the host's default.
    pub memory_mib: Option<u64>,
}

/// The set of agents, driven through a runtime and a store.
pub struct Fleet<R, S> {
    runtime: Arc<R>,
    store: S,
    admission: Option<Admission>,
    egress: Option<Arc<dyn Egress + Send + Sync>>,
    snapshots: Option<Snapshotting>,
    images: Option<Arc<dyn Images + Send + Sync>>,
    sizes: Option<(Arc<dyn MemorySizes + Send + Sync>, Ceiling)>,
}

impl<R: Runtime, S: SessionStore> Fleet<R, S> {
    /// Compose a fleet from its two adapters.
    pub fn new(runtime: R, store: S) -> Self {
        Self {
            runtime: Arc::new(runtime),
            store,
            admission: None,
            egress: None,
            snapshots: None,
            images: None,
            sizes: None,
        }
    }

    /// Record each agent's guest size in `sizes` at create, boot every resume and fork at it, and
    /// count it at that size in admission (ADR-033). A size `ceiling` refuses is refused before
    /// anything changes ([`FleetError::SizeUnsupported`]), whether named at create or recorded.
    /// Without it, every guest is the host's default and a create naming a size is refused
    /// ([`FleetError::SizesOff`]).
    pub fn with_memory_sizes(
        mut self,
        sizes: Arc<dyn MemorySizes + Send + Sync>,
        ceiling: Ceiling,
    ) -> Self {
        self.sizes = Some((sizes, ceiling));
        self
    }

    /// Record each agent's image in `images` at create, and boot every resume and fork from it.
    /// Without it, every boot uses the runtime's default image and a create naming one is
    /// refused ([`FleetError::ImagesOff`]).
    pub fn with_images(mut self, images: Arc<dyn Images + Send + Sync>) -> Self {
        self.images = Some(images);
        self
    }

    /// Checkpoint, restore and fork workspaces through `port`, keeping at most `max` checkpoints
    /// per agent (a restore's automatic one counts). Without it those calls fail with
    /// [`FleetError::SnapshotsOff`].
    pub fn with_snapshots(mut self, port: Arc<dyn Snapshots + Send + Sync>, max: usize) -> Self {
        self.snapshots = Some(Snapshotting { port, max });
        self
    }

    /// Give every boot a new proxy credential from `egress`, and take it away when the VM goes.
    /// Without it, VMs boot with the image's credential-less proxy settings (the base list).
    pub fn with_egress(mut self, egress: Arc<dyn Egress + Send + Sync>) -> Self {
        self.egress = Some(egress);
        self
    }

    /// Refuse a create or resume whose guest would not fit `/dev/shm` with `margin_mib` to spare.
    /// Every guest running or being created counts at its recorded or default size, since touched guest
    /// pages are never given back. The caller serializes lifecycle calls (the gateway holds one
    /// lock across them), so the check and the start cannot interleave with another's; a create
    /// split by [`Self::reserve`] holds its slot as `Creating` while it boots unlocked.
    pub fn with_admission(mut self, capacity: Box<dyn Capacity + Send>, margin_mib: u64) -> Self {
        self.admission = Some(Admission {
            capacity,
            margin_mib,
        });
        self
    }

    /// What admission sees now; `None` without admission control.
    pub fn capacity(&self) -> Result<Option<Report>, FleetError> {
        match &self.admission {
            Some(a) => Ok(Some(self.report(a, None)?)),
            None => Ok(None),
        }
    }

    /// Current state of an agent, `None` if unknown.
    pub fn state(&self, id: &AgentId) -> Result<Option<State>, FleetError> {
        Ok(self.store.state(id)?)
    }

    /// Every known agent and its state, sorted by id.
    pub fn list(&self) -> Result<Vec<(AgentId, State)>, FleetError> {
        let mut all = self.store.list()?;
        all.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        Ok(all)
    }

    /// Provision a new agent, or re-create a destroyed one. A runtime failure leaves it `Creating`
    /// (retry with `create`, or clear it with `destroy`)
    /// (visible and destroyable) rather than silently forgotten.
    pub fn create(&self, id: &AgentId) -> Result<State, FleetError> {
        self.create_attached(id, None, &Shape::default())
    }

    /// [`Self::create`], attaching `profiles` (when given) in the same write as the credential,
    /// before the VM starts, and booting as `shape`, which every later resume reuses.
    pub fn create_attached(
        &self,
        id: &AgentId,
        profiles: Option<&[ProfileName]>,
        shape: &Shape,
    ) -> Result<State, FleetError> {
        let reserved = self.reserve(id, profiles, shape)?;
        let booted = reserved.boot();
        self.commit(&reserved, booted)
    }

    /// The fast first step of [`Self::create_attached`]: refuse a running or paused id, admit the
    /// guest, issue its credential and record it `Creating`. A destroyed id can be reused, and one
    /// stuck in `Creating` (a previous create failed) is retried; the caller keeps a second
    /// create of an id whose reservation is still booting out. `shape` is recorded (a `None`
    /// part removes an earlier record, so the agent boots on that default).
    pub fn reserve(
        &self,
        id: &AgentId,
        profiles: Option<&[ProfileName]>,
        shape: &Shape,
    ) -> Result<Reserved<R>, FleetError> {
        if matches!(self.store.state(id)?, Some(State::Running | State::Paused)) {
            return Err(FleetError::AlreadyExists(id.clone()));
        }
        if shape.image.is_some() && self.images.is_none() {
            return Err(FleetError::ImagesOff);
        }
        self.bootable(id, shape.memory_mib)?;
        self.admit(id, shape.memory_mib)?;
        self.stage(id, profiles, shape)
    }

    /// The last step: a booted reservation becomes `Running`; a failed boot revokes its
    /// credential and leaves the agent `Creating` (retry with a create, or destroy it).
    pub fn commit(
        &self,
        reserved: &Reserved<R>,
        booted: Result<(), PortError>,
    ) -> Result<State, FleetError> {
        self.started(&reserved.id, booted)?;
        self.persist(&reserved.id, State::Creating, Command::Ready)
    }

    /// Record `id`'s shape, issue its credential and record it `Creating`.
    fn stage(
        &self,
        id: &AgentId,
        profiles: Option<&[ProfileName]>,
        shape: &Shape,
    ) -> Result<Reserved<R>, FleetError> {
        if let Some(images) = &self.images {
            images.set_image(id, shape.image.as_ref())?;
        }
        if let Some((sizes, _)) = &self.sizes {
            sizes.set_memory_mib(id, shape.memory_mib)?;
        }
        let boot = self
            .issue(id, profiles)?
            .with_image(shape.image.clone())
            .with_memory(shape.memory_mib);
        self.store.set_state(id, State::Creating)?;
        Ok(Reserved {
            id: id.clone(),
            boot,
            runtime: Arc::clone(&self.runtime),
        })
    }

    /// Stage `id` and boot it on its workspace (made if missing). A failed boot leaves it
    /// `Creating`.
    fn boot_new(
        &self,
        id: &AgentId,
        profiles: Option<&[ProfileName]>,
        shape: &Shape,
    ) -> Result<State, FleetError> {
        let reserved = self.stage(id, profiles, shape)?;
        let booted = reserved.boot();
        self.commit(&reserved, booted)
    }

    /// Stop the agent's VM, keeping its volume. Its credential is revoked first.
    pub fn pause(&self, id: &AgentId) -> Result<State, FleetError> {
        self.step(id, Command::Pause, |r| {
            self.revoke(id)?;
            r.pause(id)
        })
    }

    /// Start a paused agent, on the image and at the guest size recorded at its create.
    pub fn resume(&self, id: &AgentId) -> Result<State, FleetError> {
        let from = self
            .store
            .state(id)?
            .ok_or_else(|| FleetError::NotFound(id.clone()))?;
        from.apply(Command::Resume)?;
        let memory_mib = self.memory_mib(id)?;
        self.bootable(id, memory_mib)?;
        self.admit(id, memory_mib)?;
        let boot = self
            .issue(id, None)?
            .with_image(self.image(id)?)
            .with_memory(memory_mib);
        self.step(id, Command::Resume, |r| {
            self.started(id, r.resume(id, &boot))
        })
    }

    /// Tear the agent down, keeping its workspace; its record stays as `Destroyed`. `purge` also
    /// removes the workspace, and is allowed on an agent that is already destroyed; it also
    /// forgets the agent's egress line.
    pub fn destroy(&self, id: &AgentId, purge: bool) -> Result<State, FleetError> {
        if purge && self.store.state(id)? == Some(State::Destroyed) {
            self.runtime.destroy(id, true)?;
            self.purged(id)?;
            return Ok(State::Destroyed);
        }
        let state = self.step(id, Command::Destroy, |r| {
            self.revoke(id)?;
            r.destroy(id, purge)
        })?;
        if purge {
            self.purged(id)?;
        }
        Ok(state)
    }

    /// `id`'s workspace is gone: delete its checkpoints and forget its shape and egress line.
    fn purged(&self, id: &AgentId) -> Result<(), PortError> {
        if let Some(s) = &self.snapshots {
            s.port.purge(id)?;
        }
        if let Some(images) = &self.images {
            images.set_image(id, None)?;
        }
        if let Some((sizes, _)) = &self.sizes {
            sizes.set_memory_mib(id, None)?;
        }
        self.forget(id)
    }

    /// `id`'s checkpoints, oldest first, and the most it may keep.
    pub fn checkpoints(&self, id: &AgentId) -> Result<(Vec<Checkpoint>, usize), FleetError> {
        let s = self.snaps()?;
        self.known(id)?;
        Ok((s.port.checkpoints(id)?, s.max))
    }

    /// Snapshot `id`'s workspace read-only. Running or paused; refused at the cap.
    pub fn checkpoint(
        &self,
        id: &AgentId,
        label: Option<&Label>,
    ) -> Result<CheckpointId, FleetError> {
        let s = self.snaps()?;
        checkpoint::check(id, Op::Checkpoint, self.known(id)?, s.port.volume(id)?)?;
        checkpoint::check_room(id, s.port.checkpoints(id)?.len(), s.max)?;
        Ok(s.port.checkpoint(id, label)?)
    }

    /// Delete one of `id`'s checkpoints.
    pub fn delete_checkpoint(&self, id: &AgentId, cp: &CheckpointId) -> Result<(), FleetError> {
        let s = self.snaps()?;
        self.known(id)?;
        self.has_checkpoint(s, id, cp)?;
        Ok(s.port.delete(id, cp)?)
    }

    /// Put checkpoint `cp` back as `id`'s workspace. Paused only; the workspace it replaces is
    /// kept as a checkpoint first (so the cap must leave room), whose id is returned.
    pub fn restore(&self, id: &AgentId, cp: &CheckpointId) -> Result<CheckpointId, FleetError> {
        let s = self.snaps()?;
        checkpoint::check(id, Op::Restore, self.known(id)?, s.port.volume(id)?)?;
        let count = self.has_checkpoint(s, id, cp)?;
        checkpoint::check_room(id, count, s.max)?;
        Ok(s.port.restore(id, cp)?)
    }

    /// Create agent `to` on a writable snapshot of `from`'s workspace, or of its checkpoint `cp`,
    /// attaching `profiles` like a create. Besides files, only `from`'s image and guest size come
    /// along (so a fork of a desktop agent is one): not its egress profiles, not its jobs. A failed boot leaves `to` `Creating` on its forked workspace.
    pub fn fork(
        &self,
        from: &AgentId,
        cp: Option<&CheckpointId>,
        to: &AgentId,
        profiles: Option<&[ProfileName]>,
    ) -> Result<State, FleetError> {
        let s = self.snaps()?;
        checkpoint::check(from, Op::Fork, self.known(from)?, s.port.volume(from)?)?;
        if let Some(cp) = cp {
            self.has_checkpoint(s, from, cp)?;
        }
        checkpoint::check_fork_target(to, self.store.state(to)?, s.port.volume(to)?)?;
        let shape = Shape {
            image: self.image(from)?,
            memory_mib: self.memory_mib(from)?,
        };
        self.bootable(to, shape.memory_mib)?;
        self.admit(to, shape.memory_mib)?;
        s.port.fork(from, cp, to)?;
        self.boot_new(to, profiles, &shape)
    }

    /// Turn `id`'s plain-directory workspace into a subvolume. Its VM must be stopped.
    pub fn migrate(&self, id: &AgentId) -> Result<(), FleetError> {
        let s = self.snaps()?;
        checkpoint::check(id, Op::Migrate, self.known(id)?, s.port.volume(id)?)?;
        Ok(s.port.migrate(id)?)
    }

    fn snaps(&self) -> Result<&Snapshotting, FleetError> {
        self.snapshots.as_ref().ok_or(FleetError::SnapshotsOff)
    }

    /// `id`'s state; unknown is an error.
    fn known(&self, id: &AgentId) -> Result<State, FleetError> {
        self.store
            .state(id)?
            .ok_or_else(|| FleetError::NotFound(id.clone()))
    }

    /// How many checkpoints `id` has, if `cp` is one of them.
    fn has_checkpoint(
        &self,
        s: &Snapshotting,
        id: &AgentId,
        cp: &CheckpointId,
    ) -> Result<usize, FleetError> {
        let all = s.port.checkpoints(id)?;
        match all.iter().any(|c| &c.id == cp) {
            true => Ok(all.len()),
            false => Err(FleetError::NoCheckpoint(id.clone(), cp.clone())),
        }
    }

    /// Bring the registry in line with the runtime after a host reboot or a VM crash: an agent
    /// recorded `Running` whose VM is gone has what it left behind (network, Kata state) cleaned
    /// up and becomes `Paused`, so `resume` boots it again on its workspace. An agent recorded
    /// `Creating` whose VM is up (the gateway stopped during its boot) has the VM stopped and its
    /// proxy credential revoked, and stays `Creating`, like a failed create: a live VM does not
    /// mean the boot finished (its CPU, memory and pids limits come after `ctr run`), so it is
    /// never promoted to `Running`. Create it again, or destroy it. Returns the agents it acted
    /// on and their state afterwards. Stops at the first failure; running it again is safe.
    pub fn reconcile(&self) -> Result<Vec<(AgentId, State)>, FleetError> {
        let live = self.runtime.running()?;
        let mut changed = Vec::new();
        for (id, state) in self.store.list()? {
            let up = live.contains(&id);
            match (state, up) {
                (State::Running, false) => {
                    self.runtime.pause(&id)?;
                    let next = self.persist(&id, state, Command::Pause)?;
                    changed.push((id, next));
                }
                (State::Creating, true) => {
                    self.runtime.pause(&id)?;
                    self.revoke(&id)?;
                    changed.push((id, State::Creating));
                }
                _ => {}
            }
        }
        if let Some(e) = &self.egress {
            e.sweep(&live)?;
        }
        Ok(changed)
    }

    /// `id`'s recorded image; `None` without a record or without [`Self::with_images`].
    pub fn image(&self, id: &AgentId) -> Result<Option<ImageRef>, FleetError> {
        match &self.images {
            Some(i) => Ok(i.image(id)?),
            None => Ok(None),
        }
    }

    /// `id`'s recorded guest size in MiB; `None` without a record or without
    /// [`Self::with_memory_sizes`].
    pub fn memory_mib(&self, id: &AgentId) -> Result<Option<u64>, FleetError> {
        match &self.sizes {
            Some((m, _)) => Ok(m.memory_mib(id)?),
            None => Ok(None),
        }
    }

    /// Refuse a guest of `memory_mib` for `id` that this host cannot boot (`None`: the default,
    /// which always can). Called before anything changes.
    fn bootable(&self, id: &AgentId, memory_mib: Option<u64>) -> Result<(), FleetError> {
        let Some(mib) = memory_mib else {
            return Ok(());
        };
        let Some((_, ceiling)) = &self.sizes else {
            return Err(FleetError::SizesOff);
        };
        ceiling
            .check(mib)
            .map_err(|why| FleetError::SizeUnsupported(id.clone(), mib, why))
    }

    /// A new credential for `id`'s boot; without egress, the image's settings.
    fn issue(&self, id: &AgentId, profiles: Option<&[ProfileName]>) -> Result<Boot, FleetError> {
        match &self.egress {
            Some(e) => Ok(e.issue(id, profiles)?),
            None => Ok(Boot::default()),
        }
    }

    fn revoke(&self, id: &AgentId) -> Result<(), PortError> {
        self.egress.as_ref().map_or(Ok(()), |e| e.revoke(id))
    }

    fn forget(&self, id: &AgentId) -> Result<(), PortError> {
        self.egress.as_ref().map_or(Ok(()), |e| e.forget(id))
    }

    /// A boot's outcome; a failed one also revokes the credential it was given.
    fn started(&self, id: &AgentId, booted: Result<(), PortError>) -> Result<(), PortError> {
        let Err(e) = booted else {
            return Ok(());
        };
        Err(match self.revoke(id) {
            Ok(()) => e,
            Err(r) => PortError {
                op: e.op,
                cause: format!("{}; revoking its credential also failed: {r}", e.cause),
            },
        })
    }

    /// Admit `id`'s guest of `memory_mib` (`None`: the default size) on top of every other running
    /// or creating one.
    fn admit(&self, id: &AgentId, memory_mib: Option<u64>) -> Result<(), FleetError> {
        let Some(a) = &self.admission else {
            return Ok(());
        };
        let r = self.report(a, Some(id))?;
        capacity::admit(
            r.committed_mib,
            memory_mib.unwrap_or(r.guest_mib),
            r.shm_total_mib,
            r.shm_free_mib,
            a.margin_mib,
        )
        .map_err(FleetError::NoCapacity)
    }

    /// The figures, counting every agent running or creating except `without`.
    fn report(&self, a: &Admission, without: Option<&AgentId>) -> Result<Report, FleetError> {
        let shm = a.capacity.shm()?;
        let guest_mib = a.capacity.guest_mib()?;
        let sizes = match &self.sizes {
            Some((m, _)) => m.all()?,
            None => Default::default(),
        };
        let live: Vec<AgentId> = self
            .store
            .list()?
            .into_iter()
            .filter(|(id, s)| matches!(s, State::Running | State::Creating) && Some(id) != without)
            .map(|(id, _)| id)
            .collect();
        let running = live.len() as u64;
        let committed_mib = live.iter().fold(0u64, |sum, id| {
            sum.saturating_add(sizes.get(id.as_str()).copied().unwrap_or(guest_mib))
        });
        Ok(Report {
            shm_total_mib: shm.total_mib,
            shm_free_mib: shm.free_mib,
            guest_mib,
            running_agents: running,
            committed_mib,
            max_more_agents: capacity::more(
                committed_mib,
                guest_mib,
                shm.total_mib,
                shm.free_mib,
                a.margin_mib,
            ),
            margin_mib: a.margin_mib,
        })
    }

    fn step(
        &self,
        id: &AgentId,
        command: Command,
        act: impl FnOnce(&R) -> Result<(), PortError>,
    ) -> Result<State, FleetError> {
        let from = self
            .store
            .state(id)?
            .ok_or_else(|| FleetError::NotFound(id.clone()))?;
        let next = from.apply(command)?;
        act(&self.runtime)?;
        self.store.set_state(id, next)?;
        Ok(next)
    }

    fn persist(&self, id: &AgentId, from: State, command: Command) -> Result<State, FleetError> {
        let next = from.apply(command)?;
        self.store.set_state(id, next)?;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::HashMap;

    use super::*;
    use ac_domain::Volume;

    #[derive(Default)]
    struct FakeStore(RefCell<HashMap<String, State>>);

    impl SessionStore for FakeStore {
        fn state(&self, id: &AgentId) -> Result<Option<State>, PortError> {
            Ok(self.0.borrow().get(id.as_str()).copied())
        }
        fn set_state(&self, id: &AgentId, s: State) -> Result<(), PortError> {
            self.0.borrow_mut().insert(id.to_string(), s);
            Ok(())
        }
        fn list(&self) -> Result<Vec<(AgentId, State)>, PortError> {
            let all = self.0.borrow();
            Ok(all.iter().map(|(k, s)| (agent(k), *s)).collect())
        }
    }

    #[derive(Default)]
    struct FakeRuntime {
        calls: RefCell<Vec<&'static str>>,
        fail: bool,
        /// What `running` reports.
        live: RefCell<Vec<AgentId>>,
        /// What each create or resume was given.
        boots: RefCell<Vec<Boot>>,
    }

    impl FakeRuntime {
        fn call(&self, op: &'static str) -> Result<(), PortError> {
            self.calls.borrow_mut().push(op);
            if self.fail {
                return Err(PortError {
                    op,
                    cause: "boom".into(),
                });
            }
            Ok(())
        }
    }

    impl Runtime for &FakeRuntime {
        fn create(&self, _: &AgentId, boot: &Boot) -> Result<(), PortError> {
            self.boots.borrow_mut().push(boot.clone());
            self.call("create")
        }
        fn pause(&self, _: &AgentId) -> Result<(), PortError> {
            self.call("pause")
        }
        fn resume(&self, _: &AgentId, boot: &Boot) -> Result<(), PortError> {
            self.boots.borrow_mut().push(boot.clone());
            self.call("resume")
        }
        fn destroy(&self, _: &AgentId, purge: bool) -> Result<(), PortError> {
            self.call(if purge { "purge" } else { "destroy" })
        }
        fn running(&self) -> Result<Vec<AgentId>, PortError> {
            self.call("running").map(|()| self.live.borrow().clone())
        }
    }

    fn agent(s: &str) -> AgentId {
        AgentId::parse(s).unwrap_or_else(|e| panic!("{e}"))
    }

    fn id() -> AgentId {
        agent("a1")
    }

    #[test]
    fn reconcile_pauses_running_agents_whose_vm_is_gone_and_stops_half_booted_creates() {
        let store = FakeStore::default();
        for (name, state) in [
            ("up", State::Running),
            ("gone", State::Running),
            ("asleep", State::Paused),
            ("dead", State::Destroyed),
            ("half", State::Creating),
            ("booted", State::Creating),
        ] {
            let _ = store.set_state(&agent(name), state);
        }
        let rt = FakeRuntime {
            live: RefCell::new(vec![agent("up"), agent("booted")]),
            ..Default::default()
        };
        let fleet = Fleet::new(&rt, store);
        let mut changed = fleet.reconcile().unwrap_or_else(|e| panic!("{e}"));
        changed.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        assert_eq!(
            changed,
            [
                (agent("booted"), State::Creating),
                (agent("gone"), State::Paused)
            ]
        );
        assert_eq!(*rt.calls.borrow(), ["running", "pause", "pause"]);
        let state = |n| fleet.state(&agent(n)).ok().flatten();
        assert_eq!(state("gone"), Some(State::Paused));
        assert_eq!(state("up"), Some(State::Running));
        assert_eq!(state("half"), Some(State::Creating));
        assert_eq!(state("booted"), Some(State::Creating), "never promoted");
        // Nothing left to do the second time (the half boot's VM is gone now); the agent can be
        // resumed.
        rt.live.borrow_mut().retain(|a| *a != agent("booted"));
        assert!(matches!(fleet.reconcile().as_deref(), Ok([])));
        assert!(matches!(fleet.resume(&agent("gone")), Ok(State::Running)));
    }

    #[test]
    fn reconcile_failure_leaves_the_record_running() {
        let store = FakeStore::default();
        let _ = store.set_state(&id(), State::Running);
        let rt = FakeRuntime {
            fail: true,
            ..Default::default()
        };
        let fleet = Fleet::new(&rt, store);
        assert!(matches!(fleet.reconcile(), Err(FleetError::Port(_))));
        assert_eq!(fleet.state(&id()).ok().flatten(), Some(State::Running));
    }

    #[test]
    fn full_lifecycle() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default());
        assert!(matches!(fleet.create(&id()), Ok(State::Running)));
        assert!(matches!(fleet.pause(&id()), Ok(State::Paused)));
        assert!(matches!(fleet.resume(&id()), Ok(State::Running)));
        assert!(matches!(fleet.destroy(&id(), false), Ok(State::Destroyed)));
        assert_eq!(*rt.calls.borrow(), ["create", "pause", "resume", "destroy"]);
    }

    #[test]
    fn state_reports_unknown_then_current() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default());
        assert!(matches!(fleet.state(&id()), Ok(None)));
        let _ = fleet.create(&id());
        assert!(matches!(fleet.state(&id()), Ok(Some(State::Running))));
    }

    #[test]
    fn duplicate_create_refused_without_runtime_call() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default());
        let _ = fleet.create(&id());
        assert!(matches!(
            fleet.create(&id()),
            Err(FleetError::AlreadyExists(_))
        ));
        assert_eq!(rt.calls.borrow().len(), 1);
    }

    #[test]
    fn failed_create_can_be_retried() {
        let failing = FakeRuntime {
            fail: true,
            ..Default::default()
        };
        let store = FakeStore::default();
        let first = Fleet::new(&failing, store);
        assert!(matches!(first.create(&id()), Err(FleetError::Port(_))));
        let working = FakeRuntime::default();
        let retry = Fleet::new(&working, first.store);
        assert!(matches!(retry.create(&id()), Ok(State::Running)));
    }

    #[test]
    fn destroyed_id_can_be_recreated() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default());
        let _ = fleet.create(&id());
        let _ = fleet.destroy(&id(), false);
        assert!(matches!(fleet.create(&id()), Ok(State::Running)));
        assert_eq!(*rt.calls.borrow(), ["create", "destroy", "create"]);
    }

    #[test]
    fn purge_works_live_or_after_destroy_but_not_on_unknown() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default());
        assert!(matches!(
            fleet.destroy(&id(), true),
            Err(FleetError::NotFound(_))
        ));
        let _ = fleet.create(&id());
        assert!(matches!(fleet.destroy(&id(), true), Ok(State::Destroyed)));
        let _ = fleet.create(&id());
        let _ = fleet.destroy(&id(), false);
        assert!(matches!(fleet.destroy(&id(), true), Ok(State::Destroyed)));
        assert!(matches!(
            fleet.destroy(&id(), false),
            Err(FleetError::Illegal(_))
        ));
        assert_eq!(
            *rt.calls.borrow(),
            ["create", "purge", "create", "destroy", "purge"]
        );
    }

    #[test]
    fn illegal_and_unknown_never_reach_runtime() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default());
        assert!(matches!(fleet.pause(&id()), Err(FleetError::NotFound(_))));
        let _ = fleet.create(&id());
        assert!(matches!(fleet.resume(&id()), Err(FleetError::Illegal(_))));
        assert_eq!(*rt.calls.borrow(), ["create"]);
    }

    /// Records every call as text; `fail` names the operation that fails.
    #[derive(Default)]
    struct FakeEgress {
        calls: std::sync::Mutex<Vec<String>>,
        fail: Option<&'static str>,
    }

    impl FakeEgress {
        fn call(&self, op: &'static str, line: String) -> Result<(), PortError> {
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(line);
            match self.fail {
                Some(f) if f == op => Err(PortError {
                    op,
                    cause: "disk full".into(),
                }),
                _ => Ok(()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }
    }

    impl Egress for FakeEgress {
        fn issue(&self, id: &AgentId, p: Option<&[ProfileName]>) -> Result<Boot, PortError> {
            let p = p.map_or("-".to_owned(), ac_domain::egress::names);
            self.call("issue", format!("issue {id} {p}"))?;
            Ok(Boot::default().with_env("HTTPS_PROXY", format!("http://{id}:secret@proxy")))
        }
        fn revoke(&self, id: &AgentId) -> Result<(), PortError> {
            self.call("revoke", format!("revoke {id}"))
        }
        fn forget(&self, id: &AgentId) -> Result<(), PortError> {
            self.call("forget", format!("forget {id}"))
        }
        fn sweep(&self, live: &[AgentId]) -> Result<Vec<AgentId>, PortError> {
            let live: Vec<String> = live.iter().map(ToString::to_string).collect();
            self.call("sweep", format!("sweep {}", live.join(",")))
                .map(|()| Vec::new())
        }
    }

    fn with_egress<'a>(
        rt: &'a FakeRuntime,
        fail: Option<&'static str>,
    ) -> (Fleet<&'a FakeRuntime, FakeStore>, Arc<FakeEgress>) {
        let egress = Arc::new(FakeEgress {
            fail,
            ..Default::default()
        });
        let fleet = Fleet::new(rt, FakeStore::default()).with_egress(egress.clone());
        (fleet, egress)
    }

    #[test]
    fn every_boot_gets_a_new_credential_and_every_stop_revokes_it() {
        let rt = FakeRuntime::default();
        let (fleet, egress) = with_egress(&rt, None);
        let rust = [ProfileName::parse("rust").unwrap_or_else(|e| panic!("{e}"))];
        assert!(matches!(
            fleet.create_attached(&id(), Some(&rust), &Shape::default()),
            Ok(State::Running)
        ));
        assert!(matches!(fleet.pause(&id()), Ok(State::Paused)));
        assert!(matches!(fleet.resume(&id()), Ok(State::Running)));
        assert!(matches!(fleet.destroy(&id(), false), Ok(State::Destroyed)));
        assert!(matches!(fleet.destroy(&id(), true), Ok(State::Destroyed)));
        assert_eq!(
            egress.calls(),
            [
                "issue a1 rust",
                "revoke a1",
                "issue a1 -",
                "revoke a1",
                "forget a1"
            ]
        );
        assert_eq!(
            *rt.calls.borrow(),
            ["create", "pause", "resume", "destroy", "purge"]
        );
        // What the runtime booted with came from the issue.
        let boots = rt.boots.borrow().clone();
        assert_eq!(boots.len(), 2);
        assert!(boots
            .iter()
            .all(|b| b.env()[0].1 == "http://a1:secret@proxy"));
        // A live purge revokes, then forgets.
        let _ = fleet.create(&agent("a2"));
        let _ = fleet.destroy(&agent("a2"), true);
        assert_eq!(
            egress.calls()[5..],
            ["issue a2 -", "revoke a2", "forget a2"]
        );
    }

    #[test]
    fn a_credential_that_cannot_be_stored_fails_the_boot_before_the_vm_starts() {
        let rt = FakeRuntime::default();
        let (fleet, egress) = with_egress(&rt, Some("issue"));
        assert!(matches!(fleet.create(&id()), Err(FleetError::Port(_))));
        assert_eq!(fleet.state(&id()).ok().flatten(), None);
        assert!(rt.calls.borrow().is_empty());
        assert_eq!(egress.calls(), ["issue a1 -"]);
        let _ = fleet.store.set_state(&id(), State::Paused);
        assert!(matches!(fleet.resume(&id()), Err(FleetError::Port(_))));
        assert_eq!(fleet.state(&id()).ok().flatten(), Some(State::Paused));
        assert!(rt.calls.borrow().is_empty());
    }

    #[test]
    fn a_failed_start_revokes_the_credential_it_was_given() {
        let rt = FakeRuntime {
            fail: true,
            ..Default::default()
        };
        let (fleet, egress) = with_egress(&rt, None);
        assert!(matches!(fleet.create(&id()), Err(FleetError::Port(_))));
        let _ = fleet.store.set_state(&agent("a2"), State::Paused);
        assert!(matches!(
            fleet.resume(&agent("a2")),
            Err(FleetError::Port(_))
        ));
        assert_eq!(
            egress.calls(),
            ["issue a1 -", "revoke a1", "issue a2 -", "revoke a2"]
        );
        // Both failing: the boot's error, with the revoke's after it.
        let (fleet, _) = with_egress(&rt, Some("revoke"));
        let err = fleet
            .create(&id())
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            err.contains("boom; revoking its credential also failed"),
            "{err}"
        );
    }

    #[test]
    fn a_revoke_that_fails_stops_the_pause_before_the_vm_stops() {
        let rt = FakeRuntime::default();
        let (fleet, egress) = with_egress(&rt, Some("revoke"));
        let _ = fleet.store.set_state(&id(), State::Running);
        assert!(matches!(fleet.pause(&id()), Err(FleetError::Port(_))));
        assert!(matches!(
            fleet.destroy(&id(), false),
            Err(FleetError::Port(_))
        ));
        assert!(rt.calls.borrow().is_empty());
        assert_eq!(fleet.state(&id()).ok().flatten(), Some(State::Running));
        assert_eq!(egress.calls(), ["revoke a1", "revoke a1"]);
    }

    #[test]
    fn illegal_commands_never_touch_credentials_and_reconcile_sweeps() {
        let rt = FakeRuntime {
            live: RefCell::new(vec![agent("up")]),
            ..Default::default()
        };
        let (fleet, egress) = with_egress(&rt, None);
        assert!(fleet.pause(&id()).is_err());
        assert!(fleet.resume(&id()).is_err());
        let _ = fleet.store.set_state(&id(), State::Running);
        assert!(matches!(fleet.resume(&id()), Err(FleetError::Illegal(_))));
        assert!(matches!(
            fleet.create(&id()),
            Err(FleetError::AlreadyExists(_))
        ));
        assert!(egress.calls().is_empty());
        assert_eq!(fleet.reconcile().ok(), Some(vec![(id(), State::Paused)]));
        assert_eq!(egress.calls(), ["sweep up"]);
    }

    /// `/dev/shm` of 9000 MiB, all free, guests of 4096 MiB.
    struct Shm9000;
    impl Capacity for Shm9000 {
        fn shm(&self) -> Result<ac_ports::Shm, PortError> {
            Ok(ac_ports::Shm {
                total_mib: 9000,
                free_mib: 9000,
            })
        }
        fn guest_mib(&self) -> Result<u64, PortError> {
            Ok(4096)
        }
    }

    #[test]
    fn admission_counts_running_and_creating_guests_at_configured_size() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default()).with_admission(Box::new(Shm9000), 512);
        assert!(matches!(fleet.create(&agent("x1")), Ok(State::Running)));
        assert!(matches!(fleet.create(&agent("x2")), Ok(State::Running)));
        // 3 x 4096 + 512 > 9000: refused before any runtime call or state change.
        let third = fleet.create(&agent("x3"));
        assert!(
            matches!(
                third,
                Err(FleetError::NoCapacity(Shortfall {
                    needed_mib: 12800,
                    available_mib: 9000,
                    more: 0,
                    ..
                }))
            ),
            "{third:?}"
        );
        assert_eq!(fleet.state(&agent("x3")).ok().flatten(), None);
        // A paused agent does not count; resuming it is checked like a create.
        let _ = fleet.pause(&agent("x1"));
        assert!(matches!(fleet.create(&agent("x3")), Ok(State::Running)));
        assert!(matches!(
            fleet.resume(&agent("x1")),
            Err(FleetError::NoCapacity(_))
        ));
        assert_eq!(
            fleet.state(&agent("x1")).ok().flatten(),
            Some(State::Paused)
        );
        assert_eq!(*rt.calls.borrow(), ["create", "create", "pause", "create"]);
        let report = fleet.capacity().ok().flatten();
        assert_eq!(
            report.map(|r| (r.running_agents, r.committed_mib, r.max_more_agents)),
            Some((2, 8192, 0))
        );
    }

    #[test]
    fn a_failed_create_is_retried_without_counting_itself_twice() {
        let failing = FakeRuntime {
            fail: true,
            ..Default::default()
        };
        let first = Fleet::new(&failing, FakeStore::default());
        let _ = first.create(&agent("x1"));
        let _ = first.create(&agent("x2"));
        let working = FakeRuntime::default();
        let retry = Fleet::new(&working, first.store).with_admission(Box::new(Shm9000), 512);
        // x1 and x2 are both Creating (8192 committed): x1's retry counts only x2 besides itself.
        assert!(matches!(retry.create(&agent("x1")), Ok(State::Running)));
        assert!(matches!(
            retry.create(&agent("x3")),
            Err(FleetError::NoCapacity(_))
        ));
    }

    #[test]
    fn runtime_failure_leaves_state_unchanged() {
        let rt = FakeRuntime {
            fail: true,
            ..Default::default()
        };
        let store = FakeStore::default();
        let fleet = Fleet::new(&rt, store);
        assert!(matches!(fleet.create(&id()), Err(FleetError::Port(_))));
        assert_eq!(
            fleet.store.state(&id()).ok().flatten(),
            Some(State::Creating)
        );
    }

    /// Each agent's volume, and its checkpoints.
    type Disk = (HashMap<String, Volume>, HashMap<String, Vec<CheckpointId>>);

    /// Workspaces as a map, and a log of calls.
    #[derive(Default)]
    struct FakeSnaps {
        disk: std::sync::Mutex<Disk>,
        calls: std::sync::Mutex<Vec<String>>,
    }

    impl FakeSnaps {
        fn with(volumes: &[(&str, Volume)]) -> Arc<Self> {
            let s = Self::default();
            if let Ok(mut d) = s.disk.lock() {
                for (id, v) in volumes {
                    d.0.insert((*id).to_owned(), *v);
                }
            }
            Arc::new(s)
        }
        fn log(&self, call: String) {
            if let Ok(mut c) = self.calls.lock() {
                c.push(call);
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().map(|c| c.clone()).unwrap_or_default()
        }
        fn add(&self, id: &AgentId) -> CheckpointId {
            let mut d = self.disk.lock().unwrap_or_else(|e| e.into_inner());
            let list = d.1.entry(id.to_string()).or_default();
            let cp = CheckpointId::next(1_793_192_712, list);
            list.push(cp.clone());
            cp
        }
    }

    impl Snapshots for FakeSnaps {
        fn volume(&self, id: &AgentId) -> Result<Volume, PortError> {
            let d = self.disk.lock().unwrap_or_else(|e| e.into_inner());
            Ok(d.0.get(id.as_str()).copied().unwrap_or(Volume::Missing))
        }
        fn checkpoints(&self, id: &AgentId) -> Result<Vec<Checkpoint>, PortError> {
            let d = self.disk.lock().unwrap_or_else(|e| e.into_inner());
            let ids = d.1.get(id.as_str()).cloned().unwrap_or_default();
            Ok(ids
                .into_iter()
                .map(|id| Checkpoint { id, label: None })
                .collect())
        }
        fn checkpoint(&self, id: &AgentId, _: Option<&Label>) -> Result<CheckpointId, PortError> {
            self.log(format!("checkpoint {id}"));
            Ok(self.add(id))
        }
        fn delete(&self, id: &AgentId, cp: &CheckpointId) -> Result<(), PortError> {
            self.log(format!("delete {id} {cp}"));
            let mut d = self.disk.lock().unwrap_or_else(|e| e.into_inner());
            d.1.entry(id.to_string()).or_default().retain(|c| c != cp);
            Ok(())
        }
        fn restore(&self, id: &AgentId, cp: &CheckpointId) -> Result<CheckpointId, PortError> {
            self.log(format!("restore {id} {cp}"));
            Ok(self.add(id))
        }
        fn fork(
            &self,
            from: &AgentId,
            cp: Option<&CheckpointId>,
            to: &AgentId,
        ) -> Result<(), PortError> {
            self.log(format!("fork {from} {cp:?} {to}"));
            let mut d = self.disk.lock().unwrap_or_else(|e| e.into_inner());
            d.0.insert(to.to_string(), Volume::Subvolume);
            Ok(())
        }
        fn migrate(&self, id: &AgentId) -> Result<(), PortError> {
            self.log(format!("migrate {id}"));
            let mut d = self.disk.lock().unwrap_or_else(|e| e.into_inner());
            d.0.insert(id.to_string(), Volume::Subvolume);
            Ok(())
        }
        fn purge(&self, id: &AgentId) -> Result<(), PortError> {
            self.log(format!("purge {id}"));
            Ok(())
        }
    }

    fn snap_fleet<'a>(
        rt: &'a FakeRuntime,
        snaps: &Arc<FakeSnaps>,
        agents: &[(&str, State)],
    ) -> Fleet<&'a FakeRuntime, FakeStore> {
        let store = FakeStore::default();
        for (id, state) in agents {
            let _ = store.set_state(&agent(id), *state);
        }
        Fleet::new(rt, store).with_snapshots(snaps.clone(), 2)
    }

    #[test]
    fn snapshots_off_is_its_own_error() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default());
        assert!(matches!(
            fleet.checkpoint(&id(), None),
            Err(FleetError::SnapshotsOff)
        ));
    }

    #[test]
    fn checkpoint_needs_a_live_agent_on_a_subvolume_and_room() {
        let rt = FakeRuntime::default();
        let snaps = FakeSnaps::with(&[("a1", Volume::Subvolume), ("plain", Volume::Directory)]);
        let fleet = snap_fleet(
            &rt,
            &snaps,
            &[
                ("a1", State::Running),
                ("plain", State::Paused),
                ("gone", State::Destroyed),
            ],
        );
        assert!(fleet.checkpoint(&id(), None).is_ok());
        assert!(fleet.checkpoint(&id(), None).is_ok());
        let full = fleet.checkpoint(&id(), None);
        assert!(matches!(
            full,
            Err(FleetError::Refused(Refusal::Full { max: 2, .. }))
        ));
        let plain = fleet.checkpoint(&agent("plain"), None);
        assert!(matches!(
            plain,
            Err(FleetError::Refused(Refusal::Volume { .. }))
        ));
        let gone = fleet.checkpoint(&agent("gone"), None);
        assert!(matches!(
            gone,
            Err(FleetError::Refused(Refusal::State { .. }))
        ));
        assert!(matches!(
            fleet.checkpoint(&agent("nobody"), None),
            Err(FleetError::NotFound(_))
        ));
        assert_eq!(snaps.calls(), ["checkpoint a1", "checkpoint a1"]);
        let (list, max) = fleet.checkpoints(&id()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((list.len(), max), (2, 2));
    }

    #[test]
    fn restore_needs_paused_a_known_checkpoint_and_room_for_the_one_it_keeps() {
        let rt = FakeRuntime::default();
        let snaps = FakeSnaps::with(&[("a1", Volume::Subvolume)]);
        let fleet = snap_fleet(&rt, &snaps, &[("a1", State::Running)]);
        let cp = fleet
            .checkpoint(&id(), None)
            .unwrap_or_else(|e| panic!("{e}"));
        let running = fleet.restore(&id(), &cp);
        assert!(matches!(
            running,
            Err(FleetError::Refused(Refusal::State { .. }))
        ));
        let _ = fleet.pause(&id());
        let unknown = CheckpointId::parse("20200101-000000").unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(
            fleet.restore(&id(), &unknown),
            Err(FleetError::NoCheckpoint(..))
        ));
        let pre = fleet.restore(&id(), &cp).unwrap_or_else(|e| panic!("{e}"));
        assert_ne!(pre, cp);
        // Two now, the cap: the next restore has no room for the checkpoint it keeps.
        assert!(matches!(
            fleet.restore(&id(), &cp),
            Err(FleetError::Refused(Refusal::Full { .. }))
        ));
        let _ = fleet.delete_checkpoint(&id(), &pre);
        assert!(fleet.restore(&id(), &cp).is_ok());
        assert!(matches!(
            fleet.delete_checkpoint(&id(), &unknown),
            Err(FleetError::NoCheckpoint(..))
        ));
    }

    #[test]
    fn fork_snapshots_then_boots_like_a_create() {
        let rt = FakeRuntime::default();
        let snaps = FakeSnaps::with(&[("a1", Volume::Subvolume), ("old", Volume::Directory)]);
        let fleet = snap_fleet(
            &rt,
            &snaps,
            &[("a1", State::Destroyed), ("old", State::Destroyed)],
        );
        let b1 = agent("b1");
        assert!(matches!(
            fleet.fork(&id(), None, &b1, None),
            Ok(State::Running)
        ));
        assert_eq!(fleet.state(&b1).ok().flatten(), Some(State::Running));
        assert_eq!(*rt.calls.borrow(), ["create"]);
        // b1 now exists; a destroyed agent that kept its workspace is taken too.
        for to in ["b1", "old"] {
            let r = fleet.fork(&id(), None, &agent(to), None);
            assert!(
                matches!(r, Err(FleetError::Refused(Refusal::Taken(_)))),
                "{to}"
            );
        }
        let unknown = CheckpointId::parse("20200101-000000").unwrap_or_else(|e| panic!("{e}"));
        let r = fleet.fork(&id(), Some(&unknown), &agent("c1"), None);
        assert!(matches!(r, Err(FleetError::NoCheckpoint(..))));
        assert_eq!(snaps.calls(), ["fork a1 None b1"]);
    }

    #[test]
    fn migrate_needs_a_stopped_vm_and_a_plain_directory() {
        let rt = FakeRuntime::default();
        let snaps = FakeSnaps::with(&[("a1", Volume::Directory), ("up", Volume::Directory)]);
        let fleet = snap_fleet(
            &rt,
            &snaps,
            &[("a1", State::Paused), ("up", State::Running)],
        );
        let up = fleet.migrate(&agent("up"));
        assert!(matches!(
            up,
            Err(FleetError::Refused(Refusal::State { .. }))
        ));
        assert!(fleet.migrate(&id()).is_ok());
        let again = fleet.migrate(&id());
        assert!(matches!(
            again,
            Err(FleetError::Refused(Refusal::Volume { .. }))
        ));
    }

    #[test]
    fn purge_deletes_checkpoints_but_destroy_keeps_them() {
        let rt = FakeRuntime::default();
        let snaps = FakeSnaps::with(&[("a1", Volume::Subvolume)]);
        let fleet = snap_fleet(&rt, &snaps, &[("a1", State::Running)]);
        let _ = fleet.destroy(&id(), false);
        assert!(snaps.calls().is_empty());
        let _ = fleet.destroy(&id(), true);
        assert_eq!(snaps.calls(), ["purge a1"]);
    }

    /// An in-memory image record.
    #[derive(Default)]
    struct FakeImages(std::sync::Mutex<HashMap<String, ImageRef>>);

    impl Images for FakeImages {
        fn image(&self, id: &AgentId) -> Result<Option<ImageRef>, PortError> {
            let m = self.0.lock().unwrap_or_else(|e| e.into_inner());
            Ok(m.get(id.as_str()).cloned())
        }
        fn set_image(&self, id: &AgentId, image: Option<&ImageRef>) -> Result<(), PortError> {
            let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
            match image {
                Some(i) => m.insert(id.to_string(), i.clone()),
                None => m.remove(id.as_str()),
            };
            Ok(())
        }
    }

    fn desktop() -> ImageRef {
        ImageRef::parse("agent-desktop:latest").unwrap_or_else(|e| panic!("{e}"))
    }

    fn desk_shape() -> Shape {
        Shape {
            image: Some(desktop()),
            memory_mib: None,
        }
    }

    fn booted_images(rt: &FakeRuntime) -> Vec<Option<ImageRef>> {
        rt.boots
            .borrow()
            .iter()
            .map(|b| b.image().cloned())
            .collect()
    }

    #[test]
    fn a_desktop_agent_resumes_and_forks_on_its_own_image() {
        let rt = FakeRuntime::default();
        let snaps = FakeSnaps::with(&[("d1", Volume::Subvolume)]);
        let images = Arc::new(FakeImages::default());
        let fleet = snap_fleet(&rt, &snaps, &[]).with_images(images);
        let d1 = agent("d1");
        assert!(matches!(
            fleet.create_attached(&d1, None, &desk_shape()),
            Ok(State::Running)
        ));
        assert!(matches!(fleet.pause(&d1), Ok(State::Paused)));
        assert!(matches!(fleet.resume(&d1), Ok(State::Running)));
        let d2 = agent("d2");
        assert!(matches!(
            fleet.fork(&d1, None, &d2, None),
            Ok(State::Running)
        ));
        assert!(matches!(fleet.create(&id()), Ok(State::Running)));
        assert_eq!(
            booted_images(&rt),
            [Some(desktop()), Some(desktop()), Some(desktop()), None],
            "create, resume, fork, then a plain create on the default"
        );
        assert_eq!(fleet.image(&d2).ok().flatten(), Some(desktop()));
        assert_eq!(fleet.image(&id()).ok().flatten(), None);
    }

    #[test]
    fn a_plain_re_create_drops_the_image_and_a_purge_forgets_it() {
        let rt = FakeRuntime::default();
        let snaps = FakeSnaps::with(&[]);
        let fleet = snap_fleet(&rt, &snaps, &[]).with_images(Arc::new(FakeImages::default()));
        let d1 = agent("d1");
        let _ = fleet.create_attached(&d1, None, &desk_shape());
        assert!(matches!(fleet.destroy(&d1, false), Ok(State::Destroyed)));
        assert_eq!(
            fleet.image(&d1).ok().flatten(),
            Some(desktop()),
            "destroy keeps it"
        );
        assert!(matches!(fleet.create(&d1), Ok(State::Running)));
        assert_eq!(
            fleet.image(&d1).ok().flatten(),
            None,
            "a create without one is the default"
        );
        let _ = fleet.destroy(&d1, false);
        let _ = fleet.create_attached(&d1, None, &desk_shape());
        assert!(matches!(fleet.destroy(&d1, true), Ok(State::Destroyed)));
        assert_eq!(fleet.image(&d1).ok().flatten(), None);
    }

    #[test]
    fn naming_an_image_without_a_record_is_refused_before_anything_happens() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default());
        let r = fleet.create_attached(&id(), None, &desk_shape());
        assert!(matches!(r, Err(FleetError::ImagesOff)));
        assert_eq!(fleet.state(&id()).ok().flatten(), None);
        assert!(rt.calls.borrow().is_empty());
    }

    /// An in-memory memory-size record.
    #[derive(Default)]
    struct FakeSizes(std::sync::Mutex<ac_domain::memory::Sizes>);

    impl MemorySizes for FakeSizes {
        fn memory_mib(&self, id: &AgentId) -> Result<Option<u64>, PortError> {
            let m = self.0.lock().unwrap_or_else(|e| e.into_inner());
            Ok(m.get(id.as_str()).copied())
        }
        fn all(&self) -> Result<ac_domain::memory::Sizes, PortError> {
            Ok(self.0.lock().unwrap_or_else(|e| e.into_inner()).clone())
        }
        fn set_memory_mib(&self, id: &AgentId, mib: Option<u64>) -> Result<(), PortError> {
            let mut m = self.0.lock().unwrap_or_else(|e| e.into_inner());
            match mib {
                Some(v) => m.insert(id.to_string(), v),
                None => m.remove(id.as_str()),
            };
            Ok(())
        }
    }

    fn big() -> Shape {
        Shape {
            image: None,
            memory_mib: Some(6144),
        }
    }

    /// Kata allowing the size annotation up to `max` MiB.
    fn kata_max(max: u64) -> Ceiling {
        Ceiling::from_kata(&format!(
            "[hypervisor.qemu]\npath = \"/usr/bin/qemu\"\nenable_annotations = [\".*\"]\n\
             default_maxmemory = {max}\n[agent.kata]\n"
        ))
    }

    /// A record saved before this start (a restore, or a size name since removed): `r1` paused at
    /// 6144 MiB on its workspace. The fleet has no list of size names at all.
    fn saved_6144<'a>(
        rt: &'a FakeRuntime,
        snaps: &Arc<FakeSnaps>,
        egress: &Arc<FakeEgress>,
        ceiling: Ceiling,
    ) -> Fleet<&'a FakeRuntime, FakeStore> {
        let sizes = FakeSizes::default();
        let _ = sizes.set_memory_mib(&agent("r1"), Some(6144));
        snap_fleet(rt, snaps, &[("r1", State::Paused)])
            .with_egress(Arc::clone(egress) as Arc<dyn Egress + Send + Sync>)
            .with_memory_sizes(Arc::new(sizes), ceiling)
    }

    #[test]
    fn a_saved_size_boots_when_kata_still_allows_it() {
        let rt = FakeRuntime::default();
        let snaps = FakeSnaps::with(&[("r1", Volume::Subvolume)]);
        let egress = Arc::new(FakeEgress::default());
        let fleet = saved_6144(&rt, &snaps, &egress, kata_max(8192));
        assert!(matches!(fleet.resume(&agent("r1")), Ok(State::Running)));
        assert!(matches!(
            fleet.fork(&agent("r1"), None, &agent("r2"), None),
            Ok(State::Running)
        ));
        assert_eq!(booted_sizes(&rt), [Some(6144), Some(6144)]);
    }

    #[test]
    fn a_saved_size_kata_cannot_boot_is_refused_before_anything_changes() {
        let unavailable = Ceiling::from_kata("[hypervisor.qemu]\npath = \"/q\"\n[agent.kata]\n");
        for ceiling in [kata_max(4096), unavailable] {
            let rt = FakeRuntime::default();
            let snaps = FakeSnaps::with(&[("r1", Volume::Subvolume)]);
            let egress = Arc::new(FakeEgress::default());
            let fleet = saved_6144(&rt, &snaps, &egress, ceiling.clone());
            let (r1, r2) = (agent("r1"), agent("r2"));
            let resumed = fleet.resume(&r1);
            assert!(
                matches!(&resumed, Err(FleetError::SizeUnsupported(id, 6144, _)) if *id == r1),
                "{ceiling:?}: {resumed:?}"
            );
            let forked = fleet.fork(&r1, None, &r2, None);
            assert!(
                matches!(&forked, Err(FleetError::SizeUnsupported(id, 6144, _)) if *id == r2),
                "{ceiling:?}: {forked:?}"
            );
            assert!(rt.calls.borrow().is_empty(), "no boot");
            assert!(egress.calls().is_empty(), "no credential");
            assert!(snaps.calls().is_empty(), "no workspace copied");
            assert_eq!(fleet.state(&r1).ok().flatten(), Some(State::Paused));
            assert_eq!(fleet.state(&r2).ok().flatten(), None);
            assert_eq!(
                fleet.memory_mib(&r1).ok().flatten(),
                Some(6144),
                "record kept"
            );
            assert_eq!(fleet.memory_mib(&r2).ok().flatten(), None);
        }
    }

    fn booted_sizes(rt: &FakeRuntime) -> Vec<Option<u64>> {
        rt.boots.borrow().iter().map(Boot::memory_mib).collect()
    }

    #[test]
    fn a_sized_agent_resumes_and_forks_at_its_size_and_a_purge_forgets_it() {
        let rt = FakeRuntime::default();
        let snaps = FakeSnaps::with(&[("r1", Volume::Subvolume)]);
        let fleet = snap_fleet(&rt, &snaps, &[])
            .with_memory_sizes(Arc::new(FakeSizes::default()), kata_max(8192));
        let r1 = agent("r1");
        assert!(matches!(
            fleet.create_attached(&r1, None, &big()),
            Ok(State::Running)
        ));
        assert!(matches!(fleet.pause(&r1), Ok(State::Paused)));
        assert!(matches!(fleet.resume(&r1), Ok(State::Running)));
        let r2 = agent("r2");
        assert!(matches!(
            fleet.fork(&r1, None, &r2, None),
            Ok(State::Running)
        ));
        assert!(matches!(fleet.create(&id()), Ok(State::Running)));
        assert_eq!(
            booted_sizes(&rt),
            [Some(6144), Some(6144), Some(6144), None],
            "create, resume, fork, then a plain create at the default"
        );
        assert_eq!(fleet.memory_mib(&r2).ok().flatten(), Some(6144));
        let _ = fleet.destroy(&r1, true);
        assert_eq!(fleet.memory_mib(&r1).ok().flatten(), None);
    }

    #[test]
    fn admission_counts_each_agent_at_its_recorded_size() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default())
            .with_admission(Box::new(Shm9000), 512)
            .with_memory_sizes(Arc::new(FakeSizes::default()), kata_max(8192));
        let sized = Shape {
            image: None,
            memory_mib: Some(2048),
        };
        // Two 2048 guests and one default 4096: 8192 + 512 <= 9000.
        assert!(fleet.create_attached(&agent("x1"), None, &sized).is_ok());
        assert!(fleet.create_attached(&agent("x2"), None, &sized).is_ok());
        assert!(matches!(fleet.create(&agent("x3")), Ok(State::Running)));
        let report = fleet.capacity().ok().flatten();
        assert_eq!(
            report.map(|r| (r.running_agents, r.committed_mib)),
            Some((3, 8192))
        );
        // A 6144 guest is refused for its own size, not the default.
        let r = fleet.create_attached(&agent("x4"), None, &big());
        assert!(
            matches!(
                r,
                Err(FleetError::NoCapacity(Shortfall {
                    needed_mib: 14848,
                    ..
                }))
            ),
            "{r:?}"
        );
        // A paused sized agent resumes against its own size.
        let _ = fleet.pause(&agent("x3"));
        let _ = fleet.pause(&agent("x1"));
        assert!(fleet.create_attached(&agent("x4"), None, &big()).is_ok());
        assert!(matches!(
            fleet.resume(&agent("x1")),
            Err(FleetError::NoCapacity(Shortfall {
                needed_mib: 10752,
                ..
            }))
        ));
    }

    #[test]
    fn naming_a_size_without_a_record_is_refused_before_anything_happens() {
        let rt = FakeRuntime::default();
        let fleet = Fleet::new(&rt, FakeStore::default());
        let r = fleet.create_attached(&id(), None, &big());
        assert!(matches!(r, Err(FleetError::SizesOff)));
        assert_eq!(fleet.state(&id()).ok().flatten(), None);
        assert!(rt.calls.borrow().is_empty());
    }
}
