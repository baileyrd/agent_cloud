//! `ac-gateway`: serves the lifecycle API over HTTP; `ac-gateway token create|list|revoke`
//! manages its API tokens (ADR-011) while it runs.
//!
//! Env: `AC_TOKENS` (the tokens file, default /etc/agent-cloud/tokens: owned by the gateway's
//! user, mode 0600; re-read on SIGHUP and when it changes, checked each second),
//! `AC_BIND` (default 127.0.0.1:8780), `AC_IMAGE` (required: what an agent boots from when its
//! create named no image), `AC_IMAGES` (comma-separated `<name>=<image>` a create may name, such
//! as `desktop=docker.io/library/agent-desktop:latest`; card #1627, recorded per agent in
//! `$AC_DATA/state/images` and reused on resume and fork), `AC_MEMORY_SIZES` (comma-separated
//! `<name>=<MiB>` guest sizes a create may name, such as `big=6144`; ADR-033, recorded per agent
//! in `$AC_DATA/state/memory`; set, it needs Kata's `enable_annotations` to allow
//! `default_memory` and every size within `default_maxmemory`),
//! `AC_DATA` (default /var/lib/agent-cloud), `AC_CTR`, `AC_NAMESPACE`,
//! `AC_UID` (workspace owner, default 1000), `AC_NETWORK=1` (attach agents to CNI),
//! `AC_ALLOW_PUBLIC_BIND=1` to override the private-address check, `AC_TAILSCALE_SERVE=1` (behind
//! `tailscale serve` on loopback, ADR-024: failed authentications are logged with the tailnet user),
//! `AC_PROBE_INTERVAL`
//! (seconds between watchdog probes, default 30; 0 turns the watchdog off). Watchdog thresholds
//! (ADR-012; defaults in [`Thresholds`]): `AC_PROBE_BUDGET` (seconds one probe may take, 10),
//! `AC_PROBE_FAILURES` (consecutive failures before acting, 3), `AC_PROBE_WINDOW` (seconds they must
//! span, 90), `AC_BUSY_LOAD_PER_CORE` (1.0), `AC_BUSY_IO_SOME` (20), `AC_BUSY_CPU_SOME` (50). Jobs (ADR-010):
//! `AC_JOB_PERMISSION_MODE` (default `acceptEdits`), `AC_JOB_ALLOWED_TOOLS` (comma-separated,
//! default [`jobs::DEFAULT_TOOLS`]), `AC_JOB_UNSAFE=1` (`--dangerously-skip-permissions` instead),
//! `AC_JOB_DESKTOP_TOOLS` with `AC_JOB_DESKTOP_IMAGES` (extra tools for agents on those `AC_IMAGES`
//! names only; both unset by default, see [`jobs::DesktopTools`]),
//! `AC_JOB_MODEL_URL` (an `https://` URL: jobs that carry a credential reach the model there, with
//! the credential as their token; ADR-028 addendum. Unset, every job uses the agent's own login).
//! Job start gate (ADR-013; defaults in [`Limits::for_cores`]): `AC_MAX_RUNNING_JOBS` (host-wide,
//! default the core count), `AC_JOB_CPU_PSI_MAX` (start only while cpu PSI some avg10 is below
//! this, 40), `AC_JOB_START_SPACING` (least seconds between starts, 15).
//! Settings (ADR-014): `AC_PROFILE` (`idle`, `build` or `heavy`, default build); at startup the
//! gateway logs one line if its settings differ from what `ac-ctl doctor` recommends.
//! Egress profiles (ADR-016, with `AC_NETWORK=1`): `AC_EGRESS_AGENTS` (the agents file it writes,
//! default /etc/agent-cloud/egress/agents), `AC_EGRESS_PROFILES` (default
//! /etc/agent-cloud/egress/profiles), `AC_EGRESS_ALLOW` (the base list, for host counts; default
//! /etc/agent-cloud/egress-allow.txt), `AC_EGRESS_PROXY` (what credentials name, default
//! 10.89.0.1:3128). Every create and resume boots with a new credential; a malformed agents file
//! refuses the start.
//! Checkpoints (ADR-018): `AC_CHECKPOINT_MAX` (checkpoints each agent may keep, default 8),
//! `AC_BTRFS` (the btrfs binary, default `btrfs`). Checkpoints live under `$AC_DATA/checkpoints`;
//! at startup the gateway logs whether the workspace root is on btrfs and which workspaces are
//! still plain directories.
//! Per-agent limits (ADR-023; unset or empty is unlimited): `AC_AGENT_CPUS` (cores, such as 2 or
//! 1.5: `cpu.max`), `AC_AGENT_MEMORY_MIB` (host memory, guest RAM included: `memory.max`; at least
//! the guest plus 128 MiB, else the gateway refuses to start), `AC_AGENT_DISK_GIB` (a btrfs quota on
//! the workspace subvolume). Applied on every create and resume; a boot whose limits cannot be
//! applied is undone.
//! Admission (ADR-012): `AC_SHM_MARGIN_MIB` (MiB of `/dev/shm` kept free, default 512),
//! `AC_VM_MEMORY_MIB` (guest size, instead of `default_memory` in `AC_KATA_CONFIG`, default
//! /etc/kata-containers/configuration.toml), `AC_SHM_LIMIT_MIB` (testing only: treat `/dev/shm` as
//! this big; logged as a warning at startup).
//!
//! It refuses to start without a token, with `AC_TOKEN_FILE` set (removed, #640), or with a tokens
//! file that is unreadable, too open, owned by someone else or malformed. A bad later version is logged and the previous tokens stay.
//!
//! Readiness (ADR-015): with `NOTIFY_SOCKET` set (`Type=notify`) it sends `READY=1` once the
//! tokens are loaded, the reconcile has run, admission is set up and the listener is bound; a
//! start that fails exits non-zero first. SIGTERM or SIGINT sends `STOPPING=1` and exits 0
//! within a second.
//!
//! At startup it reconciles the registry with containerd once (see `Fleet::reconcile`): after a
//! host reboot, agents recorded running have no VM and become paused, and an agent recorded
//! creating whose VM is up (the gateway stopped mid-create) becomes running. A failed reconcile is
//! logged and the gateway serves anyway. It then SIGKILLs `ctr` clients an earlier gateway left
//! and detaches their tmux control clients in every running agent. The job supervisor then starts
//! on its own thread and ticks at once and every second after: it re-attaches running jobs of
//! running agents. Before that, still before `READY=1`, the jobs of agents that are not running
//! are ended in the registry only (`Jobs::startup`), so no caller sees them `running` and a resume
//! cannot race them; their end snapshots are taken by the first tick, or before the agent boots
//! if a resume comes first. No host command for jobs runs before `READY=1`, so the startup's
//! external commands stay within `TimeoutStartSec` however many jobs a reboot interrupted. Each ended job's changes are
//! compared on another thread (`Jobs::diff_next`, ADR-019); the first tick also queues the
//! compares an earlier run left.
//!
//! The watchdog ([`ac_gateway::watchdog`]) probes each running agent. It acts only on sustained
//! failures while the host is not busy, then kills the gateway's own exec clients, then stale
//! foreign ones, then reports the agent `"health":"unhealthy"` (its VM left running), re-probing
//! after each step.

use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ac_ctr::capacity::{CapacityConfig, GuestSource, HostCapacity};
use ac_ctr::facts::{collect, LinuxHost, Paths, Scope};
use ac_ctr::host::{Monotonic, ProcPressure};
use ac_ctr::{CtrConfig, CtrRuntime, Network};
use ac_domain::health::Thresholds;
use ac_domain::job::ModelUrl;
use ac_domain::memory::Ceiling;
use ac_domain::schedule::Limits;
use ac_domain::tune::rules::drift;
use ac_domain::tune::{recommend, Fact, Profile};
use ac_domain::{AgentLimits, GuestMemory, State};
use ac_fleet::Fleet;
use ac_gateway::admin::Admin;
use ac_gateway::backups::{self, Backups, HostRestorer, Systemd};
use ac_gateway::egress::EgressStore;
use ac_gateway::jobs::{self, Jobs};
use ac_gateway::notify::{self, Notify};
use ac_gateway::tokens::{self, Agents, Keys, Scopes, TokenFile, Tokens};
use ac_gateway::viewer::Hub;
use ac_gateway::watchdog::Watchdog;
use ac_gateway::web::App;
use ac_gateway::{bind, Api, Unhealthy};
use ac_store::images::ImageFile;
use ac_store::memory::MemoryFile;
use ac_store::mirror::Mirrored;
use ac_store::EngineStore;
use platform::events::{SignalEvent, SignalSource};
use platform_linux::{LinuxSignalSource, LinuxSpawner};
use rusty_serve::{Server, ShutdownHandle};

const TOKENS: &str = "/etc/agent-cloud/tokens";

type Gateway = App<CtrRuntime<LinuxSpawner>, Mirrored<Arc<EngineStore>>>;

/// A number >= 0 from the environment, `default` when unset.
fn num(key: &str, default: f64) -> Result<f64, String> {
    match std::env::var(key) {
        Ok(v) => v
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .ok_or_else(|| format!("{key}={v}: want a number >= 0")),
        Err(_) => Ok(default),
    }
}

/// The watchdog's thresholds: [`Thresholds::default`], each overridable from the environment.
fn thresholds() -> Result<Thresholds, String> {
    let d = Thresholds::default();
    let secs = |key: &str, default: Duration| -> Result<Duration, String> {
        Ok(Duration::from_secs_f64(num(key, default.as_secs_f64())?))
    };
    let failures = num("AC_PROBE_FAILURES", f64::from(d.failures))?;
    Ok(Thresholds {
        probe_budget: secs("AC_PROBE_BUDGET", d.probe_budget)?.max(Duration::from_secs(1)),
        failures: (failures as u32).max(1),
        window: secs("AC_PROBE_WINDOW", d.window)?,
        load_per_core: num("AC_BUSY_LOAD_PER_CORE", d.load_per_core)?,
        io_some: num("AC_BUSY_IO_SOME", d.io_some)?,
        cpu_some: num("AC_BUSY_CPU_SOME", d.cpu_some)?,
    })
}

/// The job start gate: [`Limits::for_cores`] for this host, each overridable from the environment.
/// `AC_JOB_MODEL_URL`, if set; a bad value stops the gateway rather than run jobs without it.
fn model_url() -> Result<Option<ModelUrl>, String> {
    match std::env::var("AC_JOB_MODEL_URL") {
        Ok(v) if !v.is_empty() => ModelUrl::parse(&v)
            .map(Some)
            .map_err(|e| format!("AC_JOB_MODEL_URL: {e}")),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(format!("AC_JOB_MODEL_URL: {e}")),
    }
}

fn limits() -> Result<Limits, String> {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let d = Limits::for_cores(u32::try_from(cores).unwrap_or(u32::MAX));
    let max = num("AC_MAX_RUNNING_JOBS", f64::from(d.max_running))?;
    if max < 1.0 || max.fract() != 0.0 {
        return Err(format!(
            "AC_MAX_RUNNING_JOBS={max}: want a whole number >= 1"
        ));
    }
    Ok(Limits {
        max_running: max as u32,
        cpu_some_max: num("AC_JOB_CPU_PSI_MAX", d.cpu_some_max)?,
        spacing_ms: (num("AC_JOB_START_SPACING", d.spacing_ms as f64 / 1000.0)? * 1000.0) as u64,
        ..d
    })
}

/// The app behind an `Arc`, shared with the watchdog.
struct Shared(Arc<Gateway>);

impl rusty_serve::SharedHandler for Shared {
    fn handle(&self, r: &rusty_serve::Request<'_>) -> rusty_serve::Response {
        self.0.handle(r)
    }
}

fn env(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

/// An optional MiB figure from the environment.
fn env_mib(key: &str) -> Result<Option<u64>, String> {
    std::env::var(key)
        .ok()
        .map(|v| v.parse::<u64>().map_err(|e| format!("{key}={v}: {e}")))
        .transpose()
}

/// `/dev/shm` and the guest size, read from this host; says where the guest size came from.
fn host_capacity() -> Result<HostCapacity, String> {
    let capacity = CapacityConfig {
        shm: "/dev/shm".into(),
        kata_config: env("AC_KATA_CONFIG", "/etc/kata-containers/configuration.toml").into(),
        guest_mib: env_mib("AC_VM_MEMORY_MIB")?,
        shm_limit_mib: env_mib("AC_SHM_LIMIT_MIB")?,
    };
    if let Some(l) = capacity.shm_limit_mib {
        eprintln!(
            "ac-gateway: WARNING: AC_SHM_LIMIT_MIB={l} is set (testing only): admission treats \
             /dev/shm as {l} MiB, not its real size"
        );
    }
    let path = capacity.kata_config.display().to_string();
    let host = HostCapacity::new(capacity);
    let (mib, source) = host.guest().map_err(|e| e.to_string())?;
    let source = match source {
        GuestSource::Override => "AC_VM_MEMORY_MIB".to_owned(),
        GuestSource::Kata(GuestMemory::Configured(_)) => format!("default_memory in {path}"),
        GuestSource::Kata(GuestMemory::KataDefault) => {
            format!("Kata's default: {path} does not set default_memory")
        }
    };
    eprintln!("ac-gateway: admission: guests count {mib} MiB each ({source})");
    Ok(host)
}

/// The limits every boot applies (ADR-023), from `AC_AGENT_*`, checked against the guest size.
fn agent_limits(capacity: &HostCapacity) -> Result<AgentLimits, String> {
    let limits = AgentLimits::from_lookup(|k| std::env::var(k).ok())?;
    let (guest, _) = capacity.guest().map_err(|e| e.to_string())?;
    limits.check(guest)?;
    eprintln!("ac-gateway: per-agent limits: {limits}");
    Ok(limits)
}

/// `AC_MEMORY_SIZES`, checked against Kata's configuration (`ceiling`) so a listed size can
/// boot (ADR-033).
fn memory_sizes(ceiling: &Ceiling) -> Result<ac_domain::memory::SizeList, String> {
    let sizes = ac_domain::memory::parse_list(&env("AC_MEMORY_SIZES", ""))
        .map_err(|e| format!("AC_MEMORY_SIZES: {e}"))?;
    ceiling.check_list(&sizes)?;
    if sizes.is_empty() {
        return Ok(sizes);
    }
    let listed: Vec<String> = sizes.iter().map(|(n, m)| format!("{n}={m}")).collect();
    eprintln!("ac-gateway: memory sizes: {}", listed.join(", "));
    Ok(sizes)
}

/// The uid this process runs as (the owner of `/proc/self`), which must own the tokens file.
fn euid() -> Result<u32, String> {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .map_err(|e| format!("/proc/self: {e}"))
}

/// The admin routes (ADR-031): tokens, and backups when `AC_BACKUP_DEST` names a destination,
/// restored with `restorer`.
fn admin(
    file: TokenFile,
    keys: Keys,
    restorer: HostRestorer<LinuxSpawner, LinuxHost<LinuxSpawner>>,
) -> Admin {
    let admin = Admin::new(file, keys);
    match std::env::var_os("AC_BACKUP_DEST").filter(|d| !d.is_empty()) {
        Some(dest) => {
            eprintln!("ac-gateway: backups: {}", Path::new(&dest).display());
            let unit = Box::new(Systemd(backups::UNIT));
            admin.with_backups(Backups::new(dest, unit, Box::new(restorer)))
        }
        None => admin,
    }
}

fn tokens_file() -> Result<TokenFile, String> {
    Ok(TokenFile::new(env("AC_TOKENS", TOKENS), euid()?))
}

/// `AC_TOKEN_FILE` was removed (#640): a gateway.env that still sets it refuses the start, so its
/// callers are not locked out silently.
fn refuse_token_file(value: Option<std::ffi::OsString>) -> Result<(), String> {
    match value {
        None => Ok(()),
        Some(_) => Err(
            "AC_TOKEN_FILE is no longer read: create an admin token with \
             `ac-gateway token create owner --scopes admin`, then remove AC_TOKEN_FILE from \
             gateway.env (docs/install.md)"
                .into(),
        ),
    }
}

/// The tokens at startup, from the file (a bad one refuses the start).
fn load_tokens(file: &mut TokenFile) -> Result<Tokens, String> {
    refuse_token_file(std::env::var_os("AC_TOKEN_FILE"))?;
    let tokens = file.reload(true)?.unwrap_or_default();
    if tokens.is_empty() {
        return Err(format!(
            "no API tokens: create one with `ac-gateway token create <name> --scopes admin` \
             (writes {})",
            file.path().display()
        ));
    }
    eprintln!(
        "ac-gateway: tokens: {} from {}",
        tokens.iter().count(),
        file.path().display()
    );
    Ok(tokens)
}

/// Each second: on SIGTERM or SIGINT, send `STOPPING=1` and stop the server; otherwise re-read
/// the tokens file if it changed or on SIGHUP (a bad version keeps the current tokens). The
/// handlers are installed by the caller.
fn watch(
    signals: LinuxSignalSource,
    mut file: TokenFile,
    keys: Keys,
    notify: Notify,
    stop: ShutdownHandle,
) {
    let mut failing: Option<String> = None;
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(1));
        let signal = signals.take();
        if let Some(s @ (SignalEvent::Terminate | SignalEvent::Interrupt)) = signal {
            eprintln!("ac-gateway: {s:?}: stopping");
            notify.send(notify::STOPPING);
            return stop.shutdown();
        }
        let force = signal == Some(SignalEvent::Hangup);
        // Published only under the file's lock (see `TokenFile::publish`); a failure keeps the
        // current set and is logged once until it changes, since it repeats every second.
        match file.publish(&keys, force) {
            Ok(Some(n)) => {
                failing = None;
                eprintln!("ac-gateway: tokens reloaded: {n} from the file");
            }
            Ok(None) => failing = None,
            Err(e) if failing.as_deref() == Some(e.as_str()) => {}
            Err(e) => {
                eprintln!("ac-gateway: tokens not reloaded, keeping the current ones: {e}");
                failing = Some(e);
            }
        }
    });
}

/// The agents file and profiles (ADR-016), read once now: a malformed agents file refuses the
/// start, since rewriting it would lose the attachments it holds.
fn egress_store() -> Result<EgressStore, String> {
    let store = EgressStore::new(
        env("AC_EGRESS_AGENTS", "/etc/agent-cloud/egress/agents"),
        env("AC_EGRESS_PROFILES", "/etc/agent-cloud/egress/profiles"),
        env("AC_EGRESS_ALLOW", "/etc/agent-cloud/egress-allow.txt"),
        &env("AC_EGRESS_PROXY", "10.89.0.1:3128"),
        euid()?,
    );
    let agents = store.load()?;
    let attached = agents.iter().filter(|a| !a.profiles.is_empty()).count();
    let profiles = ac_gateway::egress::Profiles::list(&store).unwrap_or_default();
    eprintln!(
        "ac-gateway: egress: {} agent line(s) in {} ({attached} with profiles), {} profile(s); \
         every boot gets a new proxy credential",
        agents.len(),
        store.agents_path().display(),
        profiles.len()
    );
    Ok(store)
}

/// One log line when this gateway's settings (its environment, Kata's configuration, `/dev/shm`)
/// differ from what `ac-ctl doctor` recommends for this host and `AC_PROFILE` (ADR-014). It
/// only warns; it never changes anything.
fn settings_check() {
    let kata = env("AC_KATA_CONFIG", "/etc/kata-containers/configuration.toml");
    let mut facts = match collect(
        &LinuxHost::new(LinuxSpawner),
        &Paths::system(kata.into()),
        Scope::Settings,
    ) {
        Ok(f) => f,
        Err(e) => return eprintln!("ac-gateway: settings check skipped: {e}"),
    };
    facts.gateway = Fact::Known(
        std::env::vars()
            .filter(|(k, _)| k.starts_with("AC_"))
            .collect(),
    );
    let name = env("AC_PROFILE", "build");
    let Some(profile) = Profile::parse(&name) else {
        return eprintln!(
            "ac-gateway: AC_PROFILE={name}: want idle, build or heavy; run ac-ctl doctor"
        );
    };
    if let Some(line) = drift(&recommend(&facts, profile)) {
        eprintln!(
            "ac-gateway: settings differ from the recommendation for this host (profile {name}): \
             {line}; run ac-ctl doctor"
        );
    }
}

/// `AC_CHECKPOINT_MAX`, default 8, at least 1.
fn checkpoint_max() -> Result<usize, String> {
    match env("AC_CHECKPOINT_MAX", "8").parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        Ok(_) => Err("AC_CHECKPOINT_MAX must be at least 1".to_owned()),
        Err(e) => Err(format!("AC_CHECKPOINT_MAX: {e}")),
    }
}

/// One line on whether workspaces can be checkpointed, naming those still to migrate.
fn log_volumes(rt: &CtrRuntime<LinuxSpawner>) {
    match rt.plain_workspaces() {
        Ok(None) => eprintln!("ac-gateway: checkpoints: the workspace root is not on btrfs; off"),
        Ok(Some(plain)) if plain.is_empty() => eprintln!("ac-gateway: checkpoints: on"),
        Ok(Some(plain)) => {
            let names: Vec<&str> = plain.iter().map(ac_domain::AgentId::as_str).collect();
            eprintln!(
                "ac-gateway: checkpoints: on; plain-directory workspaces to migrate (paused, \
                 ac-ctl workspace migrate <id>): {}",
                names.join(" ")
            )
        }
        Err(e) => eprintln!("ac-gateway: checkpoints: {e}"),
    }
}

fn run() -> Result<(), String> {
    let notify = Notify::from_env();
    let mut file = tokens_file()?;
    let tokens = load_tokens(&mut file)?;
    let keys = Keys::new(tokens);
    let image = std::env::var("AC_IMAGE").map_err(|_| "AC_IMAGE is required")?;
    let allowed_images = ac_domain::image::parse_allowlist(&env("AC_IMAGES", ""))
        .map_err(|e| format!("AC_IMAGES: {e}"))?;
    let addr: SocketAddr = env("AC_BIND", "127.0.0.1:8780")
        .parse()
        .map_err(|e| format!("AC_BIND: {e}"))?;
    if !bind::is_private(&addr) && env("AC_ALLOW_PUBLIC_BIND", "") != "1" {
        return Err(format!(
            "refusing to bind {addr}: not loopback, RFC 1918 or tailnet. Set AC_BIND to one of \
             those. (AC_ALLOW_PUBLIC_BIND=1 overrides this when run by hand; ac-gateway.service \
             unsets it.)"
        ));
    }
    let behind_serve = bind::behind_serve(&addr, &env("AC_TAILSCALE_SERVE", ""))?;
    let data = PathBuf::from(env("AC_DATA", "/var/lib/agent-cloud"));
    let uid: u32 = env("AC_UID", "1000")
        .parse()
        .map_err(|e| format!("AC_UID: {e}"))?;
    let networked = env("AC_NETWORK", "") == "1";
    let network = if networked {
        Some(Network::defaults(&data).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let capacity = host_capacity()?;
    let cfg = CtrConfig {
        ctr_bin: env("AC_CTR", "ctr"),
        namespace: env("AC_NAMESPACE", "agents"),
        image,
        workspace_root: data.join("workspaces"),
        checkpoint_root: data.join("checkpoints"),
        backup_root: data.join("backups"),
        btrfs_bin: env("AC_BTRFS", "btrfs"),
        env_dir: data.join("boot"),
        workspace_owner: Some((uid, uid)),
        network,
        vc_root: "/run/vc".into(),
        task_root: "/run/containerd/io.containerd.runtime.v2.task".into(),
        command_timeout: Some(std::time::Duration::from_secs(120)),
        trace: std::env::var_os("AC_TRACE").is_some(),
        limits: agent_limits(&capacity)?,
        default_guest_mib: Some(capacity.guest().map_err(|e| e.to_string())?.0),
        cgroup_root: "/sys/fs/cgroup".into(),
    };
    let interval: u64 = env("AC_PROBE_INTERVAL", "30")
        .parse()
        .map_err(|e| format!("AC_PROBE_INTERVAL: {e}"))?;
    let claude = jobs::claude_flags(
        std::env::var("AC_JOB_PERMISSION_MODE").ok().as_deref(),
        std::env::var("AC_JOB_ALLOWED_TOOLS").ok().as_deref(),
        env("AC_JOB_UNSAFE", "") == "1",
    )?;
    let desktop_tools = jobs::DesktopTools::from_settings(
        std::env::var("AC_JOB_DESKTOP_TOOLS").ok().as_deref(),
        std::env::var("AC_JOB_DESKTOP_IMAGES").ok().as_deref(),
        &allowed_images,
    )?;
    let model = model_url()?;
    let margin = env_mib("AC_SHM_MARGIN_MIB")?.unwrap_or(512);
    let gate = limits()?;
    settings_check();
    eprintln!(
        "ac-gateway: jobs: at most {} running; a job starts while cpu PSI some < {} and load < {} x \
         cores, at least {}s after the last start",
        gate.max_running,
        gate.cpu_some_max,
        gate.load_per_core,
        gate.spacing_ms as f64 / 1000.0
    );
    let runtime = CtrRuntime::new(LinuxSpawner, cfg.clone());
    let store = Arc::new(EngineStore::open(&data).map_err(|e| e.to_string())?);
    let snapshots = CtrRuntime::new(LinuxSpawner, cfg.clone());
    log_volumes(&snapshots);
    // A plain-text copy of the agent list for `ac-ctl backup` (ADR-021 addendum).
    let registry = Mirrored::new(Arc::clone(&store), ac_store::mirror::path(&data));
    if let Err(e) = registry.sync() {
        eprintln!("ac-gateway: {e}; backups will not have the agent list until it is written");
    }
    let images = Arc::new(ImageFile::new(ac_store::images::path(&data)));
    // Recorded sizes are checked against Kata on every resume and fork, list or not (ADR-033).
    let ceiling = ac_ctr::kata_ceiling(Path::new(&env(
        "AC_KATA_CONFIG",
        "/etc/kata-containers/configuration.toml",
    )));
    let mut fleet = Fleet::new(runtime, registry)
        .with_admission(Box::new(capacity), margin)
        .with_snapshots(Arc::new(snapshots), checkpoint_max()?)
        .with_images(Arc::clone(&images) as Arc<dyn ac_ports::Images + Send + Sync>)
        .with_memory_sizes(
            Arc::new(MemoryFile::new(ac_store::memory::path(&data))),
            ceiling.clone(),
        );
    let egress = match networked {
        true => Some(Arc::new(egress_store()?)),
        false => None,
    };
    if let Some(e) = &egress {
        fleet = fleet.with_egress(e.clone());
    }
    let reconciled = match fleet.reconcile() {
        Ok(changed) => {
            for (id, state) in changed {
                let why = match state {
                    State::Creating => "was half booted at a restart; VM stopped, still creating (create or destroy it)",
                    _ => "had no VM; marked paused",
                };
                eprintln!("ac-gateway: reconcile: {id} {why}");
            }
            "reconcile done"
        }
        Err(e) => {
            eprintln!("ac-gateway: reconcile: {e}");
            "reconcile failed (see the log)"
        }
    };
    let listed = fleet.list().unwrap_or_default();
    let agents = listed
        .iter()
        .filter(|(_, s)| *s != State::Destroyed)
        .count();
    let running = listed.iter().filter(|(_, s)| *s == State::Running).count();
    match fleet.capacity() {
        Ok(Some(r)) => eprintln!(
            "ac-gateway: admission: /dev/shm {} MiB ({} free), {} agent(s) running commit {} MiB, \
             margin {} MiB, {} more fit",
            r.shm_total_mib,
            r.shm_free_mib,
            r.running_agents,
            r.committed_mib,
            r.margin_mib,
            r.max_more_agents
        ),
        Ok(None) => {}
        Err(e) => eprintln!("ac-gateway: admission: {e}"),
    }
    let hub = Hub::new(
        CtrRuntime::new(LinuxSpawner, cfg.clone()),
        data.join("history"),
    )
    .with_desktop(CtrRuntime::new(LinuxSpawner, cfg.clone()));
    let notes = hub.clone();
    let mut jobs = Jobs::new(
        store.clone(),
        store,
        CtrRuntime::new(LinuxSpawner, cfg.clone()),
        data.join("jobs"),
        claude,
    )
    .with_gate(gate, ProcPressure)
    .with_changes(CtrRuntime::new(LinuxSpawner, cfg.clone()))
    .with_egress_log(CtrRuntime::new(LinuxSpawner, cfg.clone()))
    .with_notes(move |id, text| notes.note(id, text));
    if let Some(url) = model {
        eprintln!(
            "ac-gateway: jobs with a credential reach the model at {}",
            url.as_str()
        );
        jobs = jobs.with_model_url(url);
    }
    if let Some(tools) = desktop_tools {
        eprintln!("ac-gateway: jobs: desktop agents get AC_JOB_DESKTOP_TOOLS");
        jobs = jobs.with_desktop_tools(tools, images);
    }
    let jobs = Arc::new(jobs);
    jobs.startup();
    let unhealthy = Unhealthy::default();
    let mut api = Api::new(fleet)
        .with_images(allowed_images)
        .with_memory_sizes(memory_sizes(&ceiling)?)
        .with_unhealthy(Arc::clone(&unhealthy))
        .with_jobs(jobs.clone());
    if let Some(e) = egress {
        api = api.with_egress(e);
    }
    for id in api.running() {
        let term = hub.terminal();
        let cleared = term
            .kill_clients(&id, true)
            .and_then(|()| term.prepare(&id));
        if let Err(e) = cleared {
            eprintln!("ac-gateway: {id}: clearing old viewer clients: {e}");
        }
    }
    let app = App::new(api, hub.clone(), keys.clone())
        .with_jobs(Arc::clone(&jobs))
        .with_admin(admin(
            tokens_file()?,
            keys.clone(),
            HostRestorer::new(
                CtrRuntime::new(LinuxSpawner, cfg.clone()),
                LinuxHost::new(LinuxSpawner),
                &data,
            ),
        ))
        .with_tailscale_logins(behind_serve);
    let app = Arc::new(app);
    let differ = Arc::clone(&jobs);
    std::thread::spawn(move || loop {
        // A panic in one compare is logged and the next runs, so snapshots never pile up behind
        // a dead thread.
        let next = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            differ.diff_next(Duration::from_secs(60))
        }));
        if next.is_err() {
            eprintln!("ac-gateway: jobs: a change compare panicked; carrying on");
        }
    });
    std::thread::spawn(move || loop {
        jobs.tick();
        std::thread::sleep(Duration::from_secs(1));
    });
    if interval > 0 {
        let app = Arc::clone(&app);
        let every = Duration::from_secs(interval);
        let t = thresholds()?;
        eprintln!(
            "ac-gateway: watchdog: every {interval}s; acts after {} failed probes over {}s (budget \
             {}s each) while load <= {} x cores, io PSI some <= {}, cpu PSI some <= {}",
            t.failures,
            t.window.as_secs(),
            t.probe_budget.as_secs(),
            t.load_per_core,
            t.io_some,
            t.cpu_some
        );
        let notes = hub.clone();
        let mut dog = Watchdog::new(
            CtrRuntime::new(LinuxSpawner, cfg),
            ProcPressure,
            Monotonic::new(),
            t,
            unhealthy,
            Box::new(move |id, line| notes.note(id, line)),
        );
        std::thread::spawn(move || loop {
            std::thread::sleep(every);
            let running = app.api().lock().map(|a| a.running()).unwrap_or_default();
            dog.check(&running);
        });
    }
    let server = Server::bind_shared(addr, Shared(app)).map_err(|e| format!("bind {addr}: {e}"))?;
    let bound = server
        .local_addr()
        .map_err(|e| format!("bind {addr}: {e}"))?;
    let stop = server
        .shutdown_handle()
        .map_err(|e| format!("bind {addr}: {e}"))?;
    let signals = LinuxSignalSource;
    signals
        .install(&[
            SignalEvent::Hangup,
            SignalEvent::Terminate,
            SignalEvent::Interrupt,
        ])
        .map_err(|e| format!("install signal handlers: {e:?}"))?;
    // Ready: everything above that can fail has succeeded, and the listener is bound (connections
    // queue until `run` accepts them).
    eprintln!("ac-gateway listening on {bound}");
    notify.send(&notify::ready(&format!(
        "listening on {bound}; {agents} agents ({running} running); {reconciled}"
    )));
    watch(signals, file, keys, notify, stop);
    server.run().map_err(|e| e.to_string())
}

const USAGE: &str = "usage: ac-gateway token create <name> --scopes <s,...> [--agents <id,...>|*] [--expires <n>m|h|d]
       ac-gateway token list
       ac-gateway token revoke <name>
scopes: agents:read agents:write jobs:read jobs:write viewer:read viewer:control egress:write admin
  egress:write attaches egress profiles to agents (widens what they may reach); admin implies it";

/// `ac-gateway token ...`: edits the tokens file only (never the registry), so it works while the
/// gateway runs; the gateway picks the change up within a second.
fn token_cli(args: &[String]) -> Result<(), String> {
    let file = tokens_file()?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["create", name, ref rest @ ..] => {
            let (mut scopes, mut agents, mut lifetime) = (None, Agents::All, None);
            let mut rest = rest.iter();
            while let Some(flag) = rest.next() {
                let value = rest.next().ok_or(USAGE)?;
                match *flag {
                    "--scopes" => scopes = Some(Scopes::parse(value)?),
                    "--agents" => agents = Agents::parse(value)?,
                    "--expires" => lifetime = Some(tokens::parse_lifetime(value)?),
                    _ => return Err(USAGE.into()),
                }
            }
            let scopes = scopes.ok_or(USAGE)?;
            let now = tokens::unix_now();
            let secret = file.create(name, scopes, agents.clone(), now, lifetime)?;
            println!("{secret}");
            let until = lifetime.map_or_else(
                || "until revoked".to_owned(),
                |l| format!("until {}", tokens::utc(now.saturating_add(l))),
            );
            eprintln!(
                "token {name} ({scopes} for {agents}, {until}) added to {}; shown once, never stored",
                file.path().display()
            );
            Ok(())
        }
        ["list"] => {
            println!(
                "{:<20} {:<40} {:<20} {:<20} EXPIRES",
                "NAME", "SCOPES", "AGENTS", "CREATED"
            );
            let now = tokens::unix_now();
            for t in file.list()?.iter() {
                let created = t.created.map_or_else(|| "-".to_owned(), tokens::utc);
                let expires = match t.expires {
                    None => "-".to_owned(),
                    Some(e) if t.live(now) => tokens::utc(e),
                    Some(e) => format!("{} (expired)", tokens::utc(e)),
                };
                let (scopes, agents) = (t.scopes.to_string(), t.agents.to_string());
                println!(
                    "{:<20} {scopes:<40} {agents:<20} {created:<20} {expires}",
                    t.name
                );
            }
            Ok(())
        }
        ["revoke", name] => {
            file.revoke(name)?;
            eprintln!("token {name} removed from {}", file.path().display());
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("token") {
        return match token_cli(&args[1..]) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("ac-gateway token: {e}");
                std::process::ExitCode::FAILURE
            }
        };
    }
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ac-gateway: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::refuse_token_file;

    #[test]
    fn a_set_ac_token_file_refuses_the_start() {
        assert_eq!(refuse_token_file(None), Ok(()));
        for value in ["/etc/agent-cloud/gateway.token", ""] {
            let err = refuse_token_file(Some(value.into()))
                .err()
                .unwrap_or_default();
            assert!(err.starts_with("AC_TOKEN_FILE is no longer read"), "{err}");
        }
    }
}
