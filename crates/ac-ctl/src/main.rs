//! `ac-ctl`: drive the agent fleet from the shell, and check (`doctor`) or set (`tune`) the
//! host's settings from its facts (ADR-014). `doctor` and `tune` never open the registry.
//!
//! Exit codes: 0 ok, 1 operation failed (or `status` of an unknown agent), 2 bad usage, 3 the
//! data directory is in use by another process (normally `ac-gateway`, which holds it while it
//! runs): use the gateway's API instead, or stop it. `reconcile` prints one `<id> paused` line
//! per agent it changed. `create` and `resume` are refused when the guest would not fit `/dev/shm`
//! (ADR-012; the gateway's `AC_SHM_MARGIN_MIB`, `AC_VM_MEMORY_MIB`, `AC_KATA_CONFIG` and
//! `AC_SHM_LIMIT_MIB` apply here too, and so do the per-agent limits `AC_AGENT_CPUS`,
//! `AC_AGENT_MEMORY_MIB` and `AC_AGENT_DISK_GIB`, ADR-023). `doctor`: 0 all ok, 1 warnings, 4
//! errors found (2: bad usage, or it could not run). `tune`: 0 shown or applied, 1 refused or failed.
//! `create` records `--image` as the agent's image (card #1627): every later resume or fork, here
//! or through the gateway, boots from it whatever `--image` or `AC_IMAGE` says then. A create here
//! is a default-sized guest; resume and fork keep the size an agent was created with (ADR-033).

mod args;
mod backup;
mod doctor;
mod factsjson;
mod state;
mod tune;

use std::io;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ac_ctr::capacity::{CapacityConfig, HostCapacity};
use ac_ctr::facts::{collect, kata_sandboxes, HostRead, LinuxHost, Paths, Scope};
use ac_ctr::{CtrConfig, CtrRuntime, Network};
use ac_domain::tune::edit::stamp;
use ac_domain::tune::{recommend, HostFacts};
use ac_domain::{AgentLimits, ImageRef};
use ac_fleet::{Fleet, FleetError, Shape};
use ac_ports::PortError;
use ac_store::images::ImageFile;
use ac_store::memory::MemoryFile;
use ac_store::mirror::Mirrored;
use ac_store::EngineStore;
use args::{Action, Cli, Command, Doctor, Job, Snap, Tune, USAGE};
use platform_linux::LinuxSpawner;

/// Exit code when another process holds the data directory.
const IN_USE: u8 = 3;
/// Where `ac-gateway.service` reads `AC_BIND` from.
const GATEWAY_ENV: &str = "/etc/agent-cloud/gateway.env";

/// The value of the last `key=` line of `gateway_env` (the service's settings).
fn env_file_value(gateway_env: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    gateway_env
        .lines()
        .rev()
        .find_map(|l| l.trim().strip_prefix(prefix.as_str()))
        .map(str::to_owned)
}

/// A setting as the gateway sees it: `var(key)` (the process environment), else `gateway_env`.
/// sudo clears the environment, so without the file fallback ac-ctl would boot agents with none
/// of the service's limits (#27).
fn setting(
    key: &str,
    var: impl Fn(&str) -> Option<String>,
    gateway_env: Option<&str>,
) -> Option<String> {
    var(key).or_else(|| env_file_value(gateway_env?, key))
}

/// The gateway's address: `AC_BIND` from the environment or `gateway_env`, else its default.
fn gateway_bind(var: Option<String>, gateway_env: Option<String>) -> String {
    setting("AC_BIND", |_| var.clone(), gateway_env.as_deref())
        .unwrap_or_else(|| "127.0.0.1:8780".to_owned())
}

/// Whether the command boots a VM, so the agent limits must fit the guest.
fn boots(job: &Job) -> bool {
    matches!(
        job,
        Job::Agent(Action::Create | Action::Resume, _) | Job::Snap(Snap::Fork { .. })
    )
}

/// An optional MiB figure from the environment.
fn env_mib(key: &str) -> Result<Option<u64>, String> {
    std::env::var(key)
        .ok()
        .map(|v| v.parse::<u64>().map_err(|e| format!("{key}={v}: {e}")))
        .transpose()
}

/// `AC_CHECKPOINT_MAX` (default 8, at least 1): checkpoints kept per agent.
fn checkpoint_max() -> Result<usize, String> {
    let max = match std::env::var("AC_CHECKPOINT_MAX") {
        Ok(v) => v
            .parse::<usize>()
            .map_err(|e| format!("AC_CHECKPOINT_MAX={v}: {e}"))?,
        Err(_) => 8,
    };
    Ok(max.max(1))
}

fn run(cli: &Cli) -> Result<String, Box<dyn std::error::Error>> {
    let network = if cli.network {
        Some(Network::defaults(&cli.data)?)
    } else {
        None
    };
    let capacity = HostCapacity::new(CapacityConfig {
        shm: "/dev/shm".into(),
        kata_config: std::env::var("AC_KATA_CONFIG")
            .unwrap_or_else(|_| "/etc/kata-containers/configuration.toml".to_owned())
            .into(),
        guest_mib: env_mib("AC_VM_MEMORY_MIB")?,
        shm_limit_mib: env_mib("AC_SHM_LIMIT_MIB")?,
    });
    let gateway_env = std::fs::read_to_string(GATEWAY_ENV).ok();
    let limits = AgentLimits::from_lookup(|k| {
        setting(k, |k| std::env::var(k).ok(), gateway_env.as_deref())
    })?;
    // Only booting needs the guest's size; recovery commands must work without a Kata config.
    let default_guest_mib = match boots(&cli.job) {
        true => Some(capacity.guest()?.0),
        false => None,
    };
    if let (Some(guest), Some(_)) = (default_guest_mib, limits.memory_mib) {
        limits.check(guest)?;
    }
    let cfg = CtrConfig {
        ctr_bin: cli.ctr.clone(),
        namespace: cli.namespace.clone(),
        image: cli.image.clone(),
        workspace_root: cli.workspaces.clone(),
        checkpoint_root: cli.data.join("checkpoints"),
        backup_root: cli.data.join("backups"),
        btrfs_bin: std::env::var("AC_BTRFS").unwrap_or_else(|_| "btrfs".to_owned()),
        env_dir: cli.data.join("boot"),
        workspace_owner: Some((cli.uid, cli.uid)),
        network,
        vc_root: "/run/vc".into(),
        task_root: "/run/containerd/io.containerd.runtime.v2.task".into(),
        command_timeout: Some(std::time::Duration::from_secs(120)),
        trace: std::env::var_os("AC_TRACE").is_some(),
        limits,
        default_guest_mib,
        cgroup_root: "/sys/fs/cgroup".into(),
    };
    let margin = env_mib("AC_SHM_MARGIN_MIB")?.unwrap_or(512);
    let max = checkpoint_max()?;
    let snapshots = std::sync::Arc::new(CtrRuntime::new(LinuxSpawner, cfg.clone()));
    // Mirrored like the gateway's, so a change made here with the gateway stopped reaches the
    // agent list that state backups copy.
    let store = Mirrored::new(
        EngineStore::open(&cli.data)?,
        ac_store::mirror::path(&cli.data),
    );
    if let Err(e) = store.sync() {
        eprintln!("ac-ctl: {e}");
    }
    let image = ImageRef::parse(&cli.image)?;
    let images = std::sync::Arc::new(ImageFile::new(ac_store::images::path(&cli.data)));
    let fleet = Fleet::new(CtrRuntime::new(LinuxSpawner, cfg), store)
        .with_admission(Box::new(capacity), margin)
        .with_snapshots(snapshots, max)
        .with_images(images)
        .with_memory_sizes(
            std::sync::Arc::new(MemoryFile::new(ac_store::memory::path(&cli.data))),
            ac_ctr::kata_ceiling(&kata_config()),
        );
    let (action, id) = match &cli.job {
        Job::Agent(action, id) => (*action, id),
        Job::Snap(op) => return Ok(snap(&fleet, op)?),
        Job::Reconcile => {
            let changed = fleet.reconcile()?;
            if changed.is_empty() {
                return Ok("nothing to reconcile".to_owned());
            }
            let lines: Vec<String> = changed
                .iter()
                .map(|(id, state)| format!("{id} {state:?}").to_lowercase())
                .collect();
            return Ok(lines.join("\n"));
        }
    };
    let state = match action {
        Action::Create => {
            let shape = Shape {
                image: Some(image),
                memory_mib: None,
            };
            fleet.create_attached(id, None, &shape)?
        }
        Action::Pause => fleet.pause(id)?,
        Action::Resume => fleet.resume(id)?,
        Action::Destroy { purge } => fleet.destroy(id, purge)?,
        Action::Status => fleet
            .state(id)?
            .ok_or_else(|| FleetError::NotFound(id.clone()))?,
    };
    Ok(format!("{id} {state:?}").to_lowercase())
}

/// Run a workspace operation; the line(s) to print.
fn snap<R: ac_ports::Runtime, S: ac_ports::SessionStore>(
    fleet: &Fleet<R, S>,
    op: &Snap,
) -> Result<String, FleetError> {
    Ok(match op {
        Snap::List(id) => {
            let (all, max) = fleet.checkpoints(id)?;
            let mut lines: Vec<String> = all
                .iter()
                .map(|c| match &c.label {
                    Some(l) => format!("{} {}", c.id, l.as_str()),
                    None => c.id.to_string(),
                })
                .collect();
            lines.push(format!("{} of at most {max} checkpoints", all.len()));
            lines.join("\n")
        }
        Snap::Take(id, label) => fleet.checkpoint(id, label.as_ref())?.to_string(),
        Snap::Delete(id, cp) => {
            fleet.delete_checkpoint(id, cp)?;
            format!("{id} deleted {cp}")
        }
        Snap::Restore(id, cp) => {
            let kept = fleet.restore(id, cp)?;
            format!("{id} restored {cp}; the workspace it replaced is checkpoint {kept}")
        }
        Snap::Fork {
            from,
            to,
            checkpoint,
        } => {
            let state = fleet.fork(from, checkpoint.as_ref(), to, None)?;
            format!("{to} {state:?}").to_lowercase()
        }
        Snap::Migrate(id) => {
            fleet.migrate(id)?;
            format!("{id} migrated: its workspace is a subvolume")
        }
    })
}

/// Kata's configuration: `AC_KATA_CONFIG`, else the installed one.
fn kata_config() -> PathBuf {
    std::env::var("AC_KATA_CONFIG")
        .unwrap_or_else(|_| "/etc/kata-containers/configuration.toml".to_owned())
        .into()
}

fn paths(root: Option<&Path>) -> Paths {
    let p = Paths::system(kata_config());
    match root {
        Some(r) => p.rooted(r),
        None => p,
    }
}

/// The facts, from a facts file or this host, and where they came from.
fn host_facts(
    facts_file: Option<&Path>,
    root: Option<&Path>,
    scope: Scope,
) -> Result<(HostFacts, String), String> {
    if let Some(file) = facts_file {
        let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
        let facts = factsjson::from_json(&text).map_err(|e| format!("{}: {e}", file.display()))?;
        return Ok((facts, format!("facts file {}", file.display())));
    }
    let facts = collect(&LinuxHost::new(LinuxSpawner), &paths(root), scope)?;
    let source = match root {
        Some(r) => format!("this host, configuration under {}", r.display()),
        None => "this host".to_owned(),
    };
    Ok((facts, source))
}

fn run_doctor(d: &Doctor) -> Result<u8, String> {
    if d.explain {
        print!("{}", doctor::explain());
        return Ok(0);
    }
    let (facts, source) = host_facts(d.facts_file.as_deref(), d.root.as_deref(), Scope::Full)?;
    let report = doctor::report(facts, d.profile, &source)?;
    if d.json {
        println!("{}", doctor::json(&report));
    } else {
        print!("{}", doctor::table(&report));
    }
    Ok(doctor::exit_code(&report.findings))
}

/// A file tune may edit, or why it cannot be read.
fn text_of(path: &Path) -> (PathBuf, Result<String, String>) {
    let text = std::fs::read_to_string(path).map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => "root-only: run with sudo".to_owned(),
        _ => e.to_string(),
    });
    (path.to_owned(), text)
}

/// Wait up to `limit` for something to listen on `bind`. Under the `Type=notify` unit (ADR-015)
/// the restart returns only once the gateway listens, so this is a cheap second check; under an
/// older `Type=simple` unit, which reports active before it listens, it is the only one.
fn wait_for_port(bind: &str, limit: Duration) -> Result<Duration, String> {
    let addr: SocketAddr = bind.parse().map_err(|e| format!("AC_BIND={bind}: {e}"))?;
    let start = Instant::now();
    while start.elapsed() < limit {
        if TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok() {
            return Ok(start.elapsed());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(format!(
        "nothing listens on {bind} after {}s",
        limit.as_secs()
    ))
}

fn run_tune(t: &Tune) -> Result<u8, String> {
    let host = LinuxHost::new(LinuxSpawner);
    let (facts, source) = host_facts(t.facts_file.as_deref(), t.root.as_deref(), Scope::Settings)?;
    let configured = doctor::profile(None, &facts)?;
    let profile = t.profile.unwrap_or(configured);
    let p = paths(t.root.as_deref());
    let texts = if t.facts_file.is_some() {
        let none = |path: &Path| {
            (
                path.to_owned(),
                Err("facts file: no file to edit".to_owned()),
            )
        };
        tune::Texts {
            kata: none(&p.kata),
            env: none(&p.gateway_env),
            fstab: none(&p.fstab),
        }
    } else {
        tune::Texts {
            kata: text_of(&p.kata),
            env: text_of(&p.gateway_env),
            fstab: text_of(&p.fstab),
        }
    };
    let options = facts
        .shm
        .known()
        .map(|s| s.options.clone())
        .unwrap_or_default();
    let findings = recommend(&facts, profile);
    let plan = tune::plan(
        &findings,
        t.profile.map(|p| (p, configured)),
        &texts,
        &options,
    );
    println!("ac-ctl tune: profile {}, {source}", profile.name());
    print!("{}", tune::render(&plan));
    if t.facts_file.is_none() {
        for (path, text) in [&texts.kata, &texts.env, &texts.fstab] {
            if let Err(why) = text {
                println!("not checked: {}: {why}", path.display());
            }
        }
    }
    if !t.apply {
        if !plan.edits.is_empty() {
            println!("dry run: nothing written (--apply makes these edits)");
        }
        return Ok(0);
    }
    if plan.edits.is_empty() {
        return Ok(0);
    }
    if host.euid() != 0 && t.root.is_none() {
        return Err("--apply needs root (sudo), or --root DIR to edit copies".into());
    }
    let running = kata_sandboxes(&host.cmdlines());
    let used = facts.shm_used_mib.known().copied();
    if let Some(why) = tune::refusal(&plan, &running, t.force, used) {
        return Err(format!("refused: {why}"));
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for backup in tune::apply(&plan, &stamp(secs))? {
        println!("backup: {}", backup.display());
    }
    for line in tune::afterwards(&plan, &running, t.restart_gateway) {
        println!("{line}");
    }
    if t.restart_gateway {
        host.run(&["systemctl", "restart", "ac-gateway"])
            .map_err(|e| format!("systemctl restart ac-gateway: {e}"))?;
        let bind = gateway_bind(None, std::fs::read_to_string(&p.gateway_env).ok());
        let took = wait_for_port(&bind, Duration::from_secs(60))?;
        println!(
            "gateway: restarted; listening on {bind} after {:.1}s",
            took.as_secs_f64()
        );
    }
    println!("\nafter applying:");
    let (facts, source) = host_facts(None, t.root.as_deref(), Scope::Full)?;
    print!(
        "{}",
        doctor::table(&doctor::report(facts, Some(profile), &source)?)
    );
    Ok(0)
}

fn main() -> ExitCode {
    let command = match args::parse(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(e) => {
            eprintln!("ac-ctl: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let cli = match command {
        Command::Fleet(cli) => cli,
        Command::Doctor(d) => {
            return run_doctor(&d).map_or_else(
                |e| {
                    eprintln!("ac-ctl doctor: {e}");
                    ExitCode::from(2)
                },
                ExitCode::from,
            );
        }
        Command::Backup(b) => {
            return checkpoint_max()
                .and_then(|max| backup::run(&b, max))
                .map_or_else(
                    |e| {
                        eprintln!("ac-ctl: {e}");
                        ExitCode::FAILURE
                    },
                    ExitCode::from,
                );
        }
        Command::Tune(t) => {
            return run_tune(&t).map_or_else(
                |e| {
                    eprintln!("ac-ctl tune: {e}");
                    ExitCode::FAILURE
                },
                ExitCode::from,
            );
        }
    };
    match run(&cli) {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(e) => match e
            .downcast_ref::<PortError>()
            .filter(|p| p.op == ac_store::IN_USE)
        {
            Some(held) => {
                let bind = gateway_bind(
                    std::env::var("AC_BIND").ok(),
                    std::fs::read_to_string(GATEWAY_ENV).ok(),
                );
                eprintln!(
                    "ac-ctl: {}, normally ac-gateway, which holds it while it runs: use the \
                     gateway API at http://{bind} with a token (see docs/install.md), or stop \
                     ac-gateway (sudo systemctl stop ac-gateway; its agents keep running)",
                    held.cause
                );
                ExitCode::from(IN_USE)
            }
            None => {
                eprintln!("ac-ctl: {e}");
                ExitCode::FAILURE
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_bind_from_env_then_file_then_default() {
        let file =
            || Some("# x\nAC_TOKENS=/t\nAC_BIND=10.0.0.1:1\n AC_BIND=100.64.0.2:8780\n".into());
        assert_eq!(
            gateway_bind(Some("127.0.0.1:9".into()), file()),
            "127.0.0.1:9"
        );
        assert_eq!(gateway_bind(None, file()), "100.64.0.2:8780");
        assert_eq!(
            gateway_bind(None, Some("#AC_BIND=x\n".into())),
            "127.0.0.1:8780"
        );
        assert_eq!(gateway_bind(None, None), "127.0.0.1:8780");
    }

    #[test]
    fn limits_fall_back_to_gateway_env_under_an_empty_environment() {
        let file = "AC_AGENT_MEMORY_MIB=1024\nAC_AGENT_MEMORY_MIB=2560\nAC_AGENT_DISK_GIB=20\n";
        let none = |_: &str| None;
        let l = AgentLimits::from_lookup(|k| setting(k, none, Some(file)))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((l.memory_mib, l.disk_gib), (Some(2560), Some(20)));
        let env = |k: &str| (k == "AC_AGENT_MEMORY_MIB").then(|| "4096".to_owned());
        let l = AgentLimits::from_lookup(|k| setting(k, env, Some(file)))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l.memory_mib, Some(4096), "the environment wins");
        let l =
            AgentLimits::from_lookup(|k| setting(k, none, None)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(l, AgentLimits::default());
    }

    #[test]
    fn only_booting_commands_need_the_guest_size() {
        let id = || ac_domain::AgentId::parse("a1").unwrap_or_else(|e| panic!("{e}"));
        assert!(boots(&Job::Agent(Action::Create, id())));
        assert!(boots(&Job::Agent(Action::Resume, id())));
        for action in [
            Action::Pause,
            Action::Status,
            Action::Destroy { purge: true },
        ] {
            assert!(!boots(&Job::Agent(action, id())), "{action:?}");
        }
        assert!(!boots(&Job::Reconcile));
        assert!(!boots(&Job::Snap(Snap::List(id()))));
    }
}
