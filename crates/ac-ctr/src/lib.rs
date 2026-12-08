//! `Runtime` over the containerd `ctr` CLI, spawned through rustils'
//! `Spawner` so it is testable without containerd or KVM.
//!
//! Networking: Kata decides a VM's interfaces at boot, so `ctr run --cni` (which attaches the
//! network after the task starts) gives the guest nothing. Instead the adapter creates a network
//! namespace, attaches it with the CNI bridge plugin, then starts the container in it.
//!
//! A boot's environment (the proxy credential, ADR-016) goes to `ctr run --env-file`: a 0600 file
//! in a 0700 directory, removed once `ctr run` returns, so it is never in a command line.

pub mod backup;
pub mod capacity;
pub mod exec;
pub mod facts;
pub mod host;
pub mod journal;
mod limits;
pub mod snap;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use ac_domain::{AgentId, AgentLimits};
use ac_ports::{Boot, PortError, Runtime};
use platform::process::{Command, EnvSpec, ExitStatus, Spawner, Stdio};

pub use exec::{Closed, Exec};

const KATA: &str = "io.containerd.kata.v2";
/// Kata's per-sandbox guest size (ADR-033); `enable_annotations` must allow `default_memory`.
pub const MEMORY_ANNOTATION: &str = "io.katacontainers.config.hypervisor.default_memory";
const WORKSPACE_MOUNT: &str = "/workspace";

/// What Kata's configuration at `path` lets a sized guest be (ADR-033); an unreadable file
/// refuses every size, so only sized agents are affected.
pub fn kata_ceiling(path: &std::path::Path) -> ac_domain::memory::Ceiling {
    use ac_domain::memory::Ceiling;
    match std::fs::read_to_string(path) {
        Ok(toml) => Ceiling::from_kata(&toml),
        Err(e) => Ceiling::unavailable(format!("{}: {e}", path.display())),
    }
}
const CNI_PATH_ENV: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Exec ids the gateway's own long-lived execs start with, so leftovers can be found. Every own
/// prefix is listed in [`ac_domain::health::OWN_EXEC_PREFIXES`].
pub use ac_domain::health::VIEW_EXEC_PREFIX;
use ac_domain::health::{ONCE_EXEC_PREFIX, OWN_EXEC_PREFIXES, PROBE_EXEC_PREFIX};

/// Agents get no DNS: the egress proxy resolves names on the host (ADR-007). With no nameserver
/// line the guest's resolver asks its own loopback, which fails at once instead of timing out.
const DEFAULT_RESOLV_CONF: &str =
    "# No DNS: agents reach the internet only through the egress proxy (ADR-007).\n";

/// Single-plugin CNI config: a bridge, 10.89.0.0/16, without NAT (agents go out only through
/// the egress proxy on the bridge address, so nothing needs masquerading). Edit the written copy
/// to change it.
const DEFAULT_CNI_CONFIG: &str = r#"{
  "cniVersion": "1.0.0",
  "name": "agents",
  "type": "bridge",
  "bridge": "acbr0",
  "isGateway": true,
  "ipMasq": false,
  "ipam": {
    "type": "host-local",
    "ranges": [[{ "subnet": "10.89.0.0/16" }]],
    "routes": [{ "dst": "0.0.0.0/0" }]
  }
}
"#;

/// How agents are attached to a network.
#[derive(Debug, Clone)]
pub struct Network {
    /// CNI plugin binary that wires the namespace (the `bridge` plugin).
    pub plugin: PathBuf,
    /// Single-plugin CNI config (JSON) fed to the plugin on stdin.
    pub config: PathBuf,
    /// Host file bind-mounted read-only as the guest's `/etc/resolv.conf`. The default has no
    /// nameserver: agents resolve nothing themselves.
    pub resolv_conf: PathBuf,
    /// Directory holding named network namespaces (`ip netns` uses `/run/netns`).
    pub netns_dir: PathBuf,
}

impl Network {
    /// Defaults under `dir`: writes `cni-agents.json` and `resolv.conf` there if absent.
    pub fn defaults(dir: &Path) -> Result<Self, PortError> {
        let fail = |e: std::io::Error| PortError {
            op: "network config",
            cause: e.to_string(),
        };
        std::fs::create_dir_all(dir).map_err(fail)?;
        let write_once = |name: &str, body: &str| -> Result<PathBuf, PortError> {
            let path = dir.join(name);
            if !path.exists() {
                std::fs::write(&path, body).map_err(fail)?;
            }
            Ok(path)
        };
        Ok(Self {
            plugin: PathBuf::from("/usr/libexec/cni/bridge"),
            config: write_once("cni-agents.json", DEFAULT_CNI_CONFIG)?,
            resolv_conf: write_once("resolv.conf", DEFAULT_RESOLV_CONF)?,
            netns_dir: PathBuf::from("/run/netns"),
        })
    }

    fn netns(&self, id: &AgentId) -> PathBuf {
        self.netns_dir.join(format!("ac-{id}"))
    }
}

/// Static configuration for the adapter.
#[derive(Debug, Clone)]
pub struct CtrConfig {
    /// Path or name of the `ctr` binary.
    pub ctr_bin: String,
    /// containerd namespace holding agent containers.
    pub namespace: String,
    /// Image an agent boots from when its [`Boot`] names none (no recorded image).
    pub image: String,
    /// Parent directory of per-agent workspace volumes. On btrfs each new one is a subvolume
    /// (ADR-018).
    pub workspace_root: PathBuf,
    /// Parent directory of per-agent checkpoint directories (ADR-018), made 0700.
    pub checkpoint_root: PathBuf,
    /// Parent directory of per-agent backup parents (ADR-021): the last snapshot sent to a
    /// backup destination, kept so the next send is incremental. Made 0700.
    pub backup_root: PathBuf,
    /// Path or name of the `btrfs` binary (btrfs-progs).
    pub btrfs_bin: String,
    /// Directory (made 0700) for each boot's `--env-file`, which lives only while `ctr run` runs.
    pub env_dir: PathBuf,
    /// Owner (uid, gid) given to each new workspace so the unprivileged agent user can write.
    /// `None` leaves the directory owned by whoever runs the adapter.
    pub workspace_owner: Option<(u32, u32)>,
    /// Network for agents. `None`: no network.
    pub network: Option<Network>,
    /// Kata's runtime state root (`/run/vc`). A failed create removes `vm/<id>` and `sbs/<id>`.
    pub vc_root: PathBuf,
    /// containerd's task bundle root (`/run/containerd/io.containerd.runtime.v2.task`). A shim that
    /// died uncleanly leaves `<namespace>/<id>` there, and the next start fails with `file exists`.
    pub task_root: PathBuf,
    /// Kill any external command (`ctr`, `ip`, the CNI plugin) that runs longer than this, via
    /// coreutils `timeout`. `None`: wait forever.
    pub command_timeout: Option<Duration>,
    /// Print each external command to stderr before running it.
    pub trace: bool,
    /// Limits every boot applies (ADR-023); the default limits nothing.
    pub limits: AgentLimits,
    /// The default guest size `limits` were set for. A boot of another size (ADR-033) gets the
    /// same memory overhead above its own size; without it such a boot is refused when memory is
    /// limited.
    pub default_guest_mib: Option<u64>,
    /// Where cgroup v2 is mounted (`/sys/fs/cgroup`). Each sandbox's cgroup is
    /// `<cgroup_root>/<namespace>/<id>`.
    pub cgroup_root: PathBuf,
}

/// Runs each agent as a detached Kata container with a bind-mounted workspace.
pub struct CtrRuntime<S> {
    spawner: S,
    cfg: CtrConfig,
    disk: snap::Disk,
    /// Most bytes of a job's change listing read in ([`snap::DUMP_CAP`]; tests lower it).
    dump_cap: usize,
}

impl<S: Spawner> CtrRuntime<S> {
    /// Build from a process spawner and configuration.
    pub fn new(spawner: S, cfg: CtrConfig) -> Self {
        Self {
            spawner,
            cfg,
            disk: snap::Disk::LINUX,
            dump_cap: snap::DUMP_CAP,
        }
    }

    /// The configuration it was built with.
    pub fn config(&self) -> &CtrConfig {
        &self.cfg
    }

    /// The process spawner (tests read a mock's record of spawned commands through it).
    pub fn spawner(&self) -> &S {
        &self.spawner
    }

    fn workspace(&self, id: &AgentId) -> PathBuf {
        self.cfg.workspace_root.join(id.as_str())
    }

    /// Run a program to completion and return its stdout; a non-zero exit carries its message
    /// (stderr, or stdout where CNI plugins write their errors) in the error.
    fn run(
        &self,
        op: &'static str,
        program: &OsStr,
        args: &[OsString],
        env: Option<BTreeMap<OsString, OsString>>,
    ) -> Result<Vec<u8>, PortError> {
        self.run_capped(op, program, args, env, usize::MAX)
    }

    /// [`Self::run`], refusing stdout past `cap` bytes: the pipe is closed there, so the program
    /// ends on `SIGPIPE` instead of the gateway holding whatever a tenant made it print.
    fn run_capped(
        &self,
        op: &'static str,
        program: &OsStr,
        args: &[OsString],
        env: Option<BTreeMap<OsString, OsString>>,
        cap: usize,
    ) -> Result<Vec<u8>, PortError> {
        match self.exec_capped(op, program, args, env, cap)? {
            (_, Output::Over, _) => Err(PortError {
                op,
                cause: format!("{}: output over {cap} bytes", program.to_string_lossy()),
            }),
            (status, Output::Whole(stdout), _) if status.success() => Ok(stdout),
            (status, Output::Whole(stdout), stderr) => Err(failure(op, status, &stdout, &stderr)),
        }
    }

    /// Run a program to completion and return its exit status, stdout and stderr. Stdin is the
    /// null device: anything a program must read comes from a file argument or its environment.
    /// Stdout is drained before stderr, which is fine for the small outputs of these programs.
    fn exec(
        &self,
        op: &'static str,
        program: &OsStr,
        args: &[OsString],
        env: Option<BTreeMap<OsString, OsString>>,
    ) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), PortError> {
        let (status, stdout, stderr) = self.exec_capped(op, program, args, env, usize::MAX)?;
        Ok((status, stdout.whole(), stderr))
    }

    /// [`Self::exec`], keeping at most `cap` bytes of stdout.
    fn exec_capped(
        &self,
        op: &'static str,
        program: &OsStr,
        args: &[OsString],
        env: Option<BTreeMap<OsString, OsString>>,
        cap: usize,
    ) -> Result<(ExitStatus, Output, Vec<u8>), PortError> {
        match self.cfg.command_timeout {
            Some(limit) => {
                let secs = limit.as_secs().to_string();
                let mut argv = os(&["--kill-after=5", &secs]);
                argv.push(program.to_owned());
                argv.extend_from_slice(args);
                self.spawn_wait_capped(op, OsStr::new("timeout"), &argv, env, cap)
            }
            None => self.spawn_wait_capped(op, program, args, env, cap),
        }
    }

    /// Spawn `exe argv...` with stdin the null device, drain its output and wait for it.
    fn spawn_wait(
        &self,
        op: &'static str,
        exe: &OsStr,
        argv: &[OsString],
        env: Option<BTreeMap<OsString, OsString>>,
    ) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), PortError> {
        let (status, stdout, stderr) = self.spawn_wait_capped(op, exe, argv, env, usize::MAX)?;
        Ok((status, stdout.whole(), stderr))
    }

    /// [`Self::spawn_wait`], keeping at most `cap` bytes of stdout. Past that the pipe is closed
    /// and the rest is never read.
    fn spawn_wait_capped(
        &self,
        op: &'static str,
        exe: &OsStr,
        argv: &[OsString],
        env: Option<BTreeMap<OsString, OsString>>,
        cap: usize,
    ) -> Result<(ExitStatus, Output, Vec<u8>), PortError> {
        let fail = |cause: String| PortError { op, cause };
        if self.cfg.trace {
            let line: Vec<String> = std::iter::once(exe)
                .chain(argv.iter().map(OsString::as_os_str))
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            eprintln!("ac-ctr: {op}: {}", line.join(" "));
        }
        let mut cmd = Command::new(exe, "/").args(argv);
        if let Some(env) = env {
            cmd = cmd.env(EnvSpec::Explicit(env));
        }
        cmd.stdin = Stdio::Null;
        cmd.stdout = Stdio::Pipe;
        cmd.stderr = Stdio::Pipe;
        let mut child = self
            .spawner
            .spawn(&cmd)
            .map_err(|e| fail(format!("spawn {}: {e:?}", exe.to_string_lossy())))?;
        let drain = |pipe: Option<Box<dyn platform::fs::File>>, cap: usize| match pipe {
            Some(mut pipe) => {
                read_capped(pipe.as_mut(), cap).map_err(|e| fail(format!("read: {e:?}")))
            }
            None => Ok(Output::Whole(Vec::new())),
        };
        // The stdout pipe is dropped here, so a program cut off at the cap gets SIGPIPE.
        let stdout = drain(child.take_stdout(), cap)?;
        let stderr = drain(child.take_stderr(), usize::MAX)?.whole();
        let status = child.wait().map_err(|e| fail(format!("wait: {e:?}")))?;
        Ok((status, stdout, stderr))
    }

    /// `ctr -n <ns> task exec --exec-id <tag>-<id>-<pid>-<n> <id>`, before the command. Exec ids are
    /// unique per process and call, so a leftover from a crashed run never blocks a new one.
    fn exec_argv(&self, tag: &str, id: &AgentId) -> Vec<OsString> {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let exec_id = format!("{tag}-{id}-{}-{n}", std::process::id());
        os(&[
            "-n",
            &self.cfg.namespace,
            "task",
            "exec",
            "--exec-id",
            &exec_id,
            id.as_str(),
        ])
    }

    /// Start `args` in agent `id` as a long-lived [`Exec`] (stdin piped; stdout piped if
    /// `read_output`, else the null device; stderr the null device). `quit` is what makes it exit
    /// by itself. Not wrapped in `timeout`: it lives as long as its owner wants.
    pub fn spawn_exec(
        &self,
        id: &AgentId,
        args: &[&str],
        read_output: bool,
        quit: &[u8],
    ) -> Result<Exec, PortError> {
        let mut argv = self.exec_argv(VIEW_EXEC_PREFIX, id);
        argv.extend(os(args));
        if self.cfg.trace {
            eprintln!("ac-ctr: spawn_exec: {} {argv:?}", self.cfg.ctr_bin);
        }
        let mut cmd = Command::new(&self.cfg.ctr_bin, "/").args(&argv);
        cmd.stdin = Stdio::Pipe;
        cmd.stdout = if read_output {
            Stdio::Pipe
        } else {
            Stdio::Null
        };
        cmd.stderr = Stdio::Null;
        let child = self.spawner.spawn(&cmd).map_err(|e| PortError {
            op: "spawn_exec",
            cause: format!("spawn {}: {e:?}", self.cfg.ctr_bin),
        })?;
        Ok(Exec::new(child, quit, Duration::from_secs(3)))
    }

    /// Run `args` in agent `id` to completion and return its stdout. Stdin is a pipe this process
    /// holds, through an [`Exec`], until the exec is reaped: stdin EOF while the guest process
    /// lives wedges the shim, and `/dev/null` is no exception (measured 2026-10-21: 125 execs of
    /// `sleep 0.2` with `</dev/null` wedged a1; 200 with stdin held open did not). After `limit`
    /// coreutils `timeout` sends SIGTERM (which `ctr` forwards to the guest process), and SIGKILL
    /// 3 s later; stdin is dropped only after that.
    pub fn exec_once(
        &self,
        op: &'static str,
        id: &AgentId,
        args: &[&str],
        limit: Duration,
    ) -> Result<Vec<u8>, PortError> {
        self.exec_tagged(op, ONCE_EXEC_PREFIX, id, args, b"", limit)
    }

    /// [`Self::exec_once`], writing `input` to the process's stdin first. Stdin still never
    /// reaches EOF while the process lives, so the guest must read `input` by its own framing
    /// (a line, say), never to the end. Keeps secrets out of argv: `input` is never traced.
    pub fn exec_once_with_input(
        &self,
        op: &'static str,
        id: &AgentId,
        args: &[&str],
        input: &[u8],
        limit: Duration,
    ) -> Result<Vec<u8>, PortError> {
        self.exec_tagged(op, ONCE_EXEC_PREFIX, id, args, input, limit)
    }

    /// [`Self::exec_once`] with exec ids starting `tag`, and `input` written to stdin.
    fn exec_tagged(
        &self,
        op: &'static str,
        tag: &str,
        id: &AgentId,
        args: &[&str],
        input: &[u8],
        limit: Duration,
    ) -> Result<Vec<u8>, PortError> {
        let fail = |cause: String| PortError { op, cause };
        let secs = limit.as_secs().max(1).to_string();
        let mut argv = os(&["-s", "TERM", "-k", "3", &secs, &self.cfg.ctr_bin]);
        argv.extend(self.exec_argv(tag, id));
        argv.extend(os(args));
        if self.cfg.trace {
            eprintln!("ac-ctr: {op}: timeout {argv:?}");
        }
        let mut cmd = Command::new("timeout", "/").args(&argv);
        cmd.stdin = Stdio::Pipe;
        cmd.stdout = Stdio::Pipe;
        cmd.stderr = Stdio::Pipe;
        let child = self
            .spawner
            .spawn(&cmd)
            .map_err(|e| fail(format!("spawn timeout: {e:?}")))?;
        let mut exec = Exec::new(child, b"", Duration::from_secs(3));
        if !input.is_empty() {
            exec.send(input)
                .map_err(|e| fail(format!("write stdin: {e}")))?;
        }
        let drain = |pipe: Option<Box<dyn platform::fs::File>>| match pipe {
            Some(mut pipe) => read_all(pipe.as_mut()).map_err(|e| fail(format!("read: {e:?}"))),
            None => Ok(Vec::new()),
        };
        // Stdout before stderr, as in `spawn_wait`: fine for these small outputs.
        let stdout = drain(exec.take_stdout());
        let stderr = drain(exec.take_stderr());
        let status = exec.close_status();
        let (stdout, stderr) = (stdout?, stderr?);
        match status {
            Some(status) if status.success() => Ok(stdout),
            Some(status) => Err(failure(op, status, &stdout, &stderr)),
            None => Err(fail("no exit status".into())),
        }
    }

    /// Whether agent `id` answers a trivial exec within `budget`: a wedged shim never does. The
    /// exec id starts [`PROBE_EXEC_PREFIX`].
    pub fn probe(&self, id: &AgentId, budget: Duration) -> bool {
        self.exec_tagged("probe", PROBE_EXEC_PREFIX, id, &["true"], b"", budget)
            .is_ok()
    }

    /// SIGKILL host `ctr task exec` clients of agent `id`: the gateway's own (`ours_only`, by
    /// exec-id prefix) or every one. SIGKILL is the signal that frees a wedged shim (SIGTERM is
    /// forwarded through it).
    pub fn kill_exec_clients(&self, id: &AgentId, ours_only: bool) -> Result<(), PortError> {
        // Anchored to argv[0] being `ctr` (or a path to it): only ctr processes match, never a
        // shell, editor or pkill whose command line happens to contain the same words.
        let ctr = "^([^ ]*/)?ctr .* task exec --exec-id";
        let pattern = if ours_only {
            format!("{ctr} ({})-{id}-", OWN_EXEC_PREFIXES.join("|"))
        } else {
            format!("{ctr} [^ ]+ {id}( |$)")
        };
        self.pkill("kill_exec_clients", &pattern)
    }

    /// Run `ctr -n <ns> <args...>` and return its stdout.
    fn ctr_output(&self, op: &'static str, args: &[OsString]) -> Result<Vec<u8>, PortError> {
        let mut full = os(&["-n", &self.cfg.namespace]);
        full.extend_from_slice(args);
        self.run(op, OsStr::new(&self.cfg.ctr_bin), &full, None)
    }

    /// Run `ctr -n <ns> <args...>`.
    fn ctr(&self, op: &'static str, args: &[OsString]) -> Result<(), PortError> {
        self.ctr_output(op, args).map(drop)
    }

    /// Like [`Self::ctr`], but a "not found" failure is success.
    fn ctr_gone_ok(&self, op: &'static str, args: &[OsString]) -> Result<(), PortError> {
        match self.ctr(op, args) {
            Err(e) if is_already_gone(&e.cause) => Ok(()),
            other => other,
        }
    }

    /// Run the CNI plugin (`ADD` or `DEL`) against the agent's namespace.
    fn cni(
        &self,
        op: &'static str,
        net: &Network,
        verb: &str,
        id: &AgentId,
    ) -> Result<(), PortError> {
        if !net.config.is_file() {
            return Err(PortError {
                op,
                cause: format!("missing CNI config {}", net.config.display()),
            });
        }
        let plugin_dir = net.plugin.parent().unwrap_or(Path::new("/"));
        let env = BTreeMap::from(
            [
                ("CNI_COMMAND", verb.to_owned()),
                ("CNI_CONTAINERID", id.to_string()),
                ("CNI_NETNS", net.netns(id).display().to_string()),
                ("CNI_IFNAME", "eth0".to_owned()),
                ("CNI_PATH", plugin_dir.display().to_string()),
                ("PATH", CNI_PATH_ENV.to_owned()),
            ]
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        );
        // The plugin reads its config from stdin until EOF. A file redirect guarantees the EOF;
        // a pipe held open by the child would deadlock.
        let args = [
            OsString::from("-c"),
            OsString::from(r#"exec "$0" <"$1""#),
            net.plugin.clone().into_os_string(),
            net.config.clone().into_os_string(),
        ];
        self.run(op, OsStr::new("sh"), &args, Some(env)).map(drop)
    }

    fn netns_cmd(
        &self,
        op: &'static str,
        verb: &str,
        net: &Network,
        id: &AgentId,
    ) -> Result<(), PortError> {
        let name = net.netns(id);
        let name = name.file_name().unwrap_or_default().to_owned();
        self.run(
            op,
            OsStr::new("ip"),
            &[OsString::from("netns"), OsString::from(verb), name],
            None,
        )
        .map(drop)
    }

    /// Create the agent's namespace and attach it. Undoes itself on failure.
    fn network_up(&self, op: &'static str, net: &Network, id: &AgentId) -> Result<(), PortError> {
        self.netns_cmd(op, "add", net, id)?;
        self.cni(op, net, "ADD", id)
            .map_err(|e| with_cleanup(e, self.network_down(op, net, id)))
    }

    /// Detach the agent's network and remove its namespace. DEL runs even with no namespace:
    /// after a reboot /run/netns is empty but the IPAM lease on disk is not, and the next ADD
    /// would be refused as a duplicate allocation. The bridge plugin accepts DEL for a missing
    /// namespace.
    fn network_down(&self, op: &'static str, net: &Network, id: &AgentId) -> Result<(), PortError> {
        self.cni(op, net, "DEL", id)?;
        if net.netns(id).exists() {
            self.netns_cmd(op, "del", net, id)?;
        }
        Ok(())
    }

    /// Remove what an earlier failed run left under this id: its container and snapshot.
    fn remove_stale(&self, op: &'static str, id: &AgentId) -> Result<(), PortError> {
        self.ctr_gone_ok(op, &os(&["container", "delete", id.as_str()]))?;
        self.ctr_gone_ok(op, &os(&["snapshots", "rm", id.as_str()]))
    }

    /// Kill a sandbox's leftover Kata processes and remove its state dirs.
    fn kill_sandbox(&self, op: &'static str, id: &AgentId) -> Result<(), PortError> {
        for pattern in kata_patterns(id) {
            self.pkill(op, &pattern)?;
        }
        for kind in ["vm", "sbs"] {
            remove_dir_if_present(op, &self.cfg.vc_root.join(kind).join(id.as_str()))?;
        }
        let bundle = self
            .cfg
            .task_root
            .join(&self.cfg.namespace)
            .join(id.as_str());
        // `remove_dir` refuses a rootfs that is still mounted (or not empty), so nothing under a
        // live mount is ever deleted.
        match std::fs::remove_dir(bundle.join("rootfs")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(PortError {
                op,
                cause: format!("rm {}/rootfs: {e}", bundle.display()),
            }),
            _ => remove_dir_if_present(op, &bundle),
        }
    }

    /// `pkill -KILL -f <pattern>`; exit 1 (nothing matched) is success.
    fn pkill(&self, op: &'static str, pattern: &str) -> Result<(), PortError> {
        let args = os(&["-KILL", "-f", pattern]);
        match self.exec(op, OsStr::new("pkill"), &args, None)? {
            (ExitStatus::Code(0 | 1), _, _) => Ok(()),
            (status, stdout, stderr) => Err(failure(op, status, &stdout, &stderr)),
        }
    }

    /// Undo a start that failed: every step runs; the first error is returned.
    fn undo_start(
        &self,
        op: &'static str,
        id: &AgentId,
        net: Option<&Network>,
    ) -> Result<(), PortError> {
        [
            self.kill_sandbox(op, id),
            self.remove_stale(op, id),
            net.map_or(Ok(()), |net| self.network_down(op, net, id)),
        ]
        .into_iter()
        .collect()
    }

    /// Boot the agent's VM on its existing workspace: clear stale state, attach the network,
    /// start the container. A failed start undoes itself.
    fn boot(
        &self,
        op: &'static str,
        id: &AgentId,
        dir: &Path,
        boot: &Boot,
    ) -> Result<(), PortError> {
        // Removing the container fails while a task still runs in it, so the kill below never
        // reaches a live VM; it only clears what a shim that died uncleanly left behind.
        self.remove_stale(op, id)?;
        self.kill_sandbox(op, id)?;
        self.limit_disk(op, dir)?;
        let net = self.cfg.network.as_ref();
        if let Some(net) = net {
            // A VM that died without `pause` leaves a namespace (`ip netns add` would fail) or,
            // after a reboot, an IPAM lease (ADD would fail).
            self.network_down(op, net, id)?;
            self.network_up(op, net, id)?;
        }
        self.start_container(op, id, dir, net, boot)
            .map_err(|e| with_cleanup(e, self.undo_start(op, id, net)))?;
        // The VM runs now, so containerd must drop the task too, as `stop` does; every step
        // runs even if an earlier one fails, so a failed delete still kills the VM.
        self.limit_cgroup(op, id, boot.memory_mib()).map_err(|e| {
            let task = self.ctr_gone_ok(op, &os(&["task", "delete", "--force", id.as_str()]));
            let undo = [task, self.undo_start(op, id, net)];
            with_cleanup(e, undo.into_iter().collect())
        })
    }

    /// Stop the VM and remove its container, Kata leftovers and network; the workspace stays.
    /// Anything already gone counts as done, so this also clears up after a VM that died.
    fn stop(&self, op: &'static str, id: &AgentId) -> Result<(), PortError> {
        self.ctr_gone_ok(op, &os(&["task", "delete", "--force", id.as_str()]))?;
        self.ctr_gone_ok(op, &os(&["container", "delete", id.as_str()]))?;
        self.kill_sandbox(op, id)?;
        match &self.cfg.network {
            Some(net) => self.network_down(op, net, id),
            None => Ok(()),
        }
    }
}

/// A boot's environment for `ctr run --env-file`: written 0600 (`O_EXCL`) in a 0700 directory and
/// removed when dropped, which is as soon as `ctr run` has created the container or failed to.
/// `ctr` reads it in its client, so nothing needs it afterwards.
struct EnvFile(PathBuf);

impl EnvFile {
    /// `None` for an empty environment.
    fn write(dir: &Path, id: &AgentId, boot: &Boot) -> Result<Option<Self>, String> {
        if boot.env().is_empty() {
            return Ok(None);
        }
        let mut text = String::new();
        for (name, value) in boot.env() {
            if name.is_empty() || name.contains(['=', '\n', '\0']) || value.contains(['\n', '\0']) {
                return Err(format!(
                    "environment variable {name:?}: name or value refused"
                ));
            }
            text.push_str(&format!("{name}={value}\n"));
        }
        let shown = dir.display();
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {shown}: {e}"))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod {shown}: {e}"))?;
        let path = dir.join(format!("{id}.env"));
        // One left by a crash; the directory is root's alone, so nothing else put it there.
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(format!("rm {}: {e}", path.display()))
            }
            _ => {}
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let written = Self(path);
        file.write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("{}: {e}", written.0.display()))?;
        Ok(Some(written))
    }
}

impl Drop for EnvFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Report a failed create, plus its cleanup's error if cleanup failed too.
fn with_cleanup(original: PortError, cleanup: Result<(), PortError>) -> PortError {
    match cleanup {
        Ok(()) => original,
        Err(e) => PortError {
            op: original.op,
            cause: format!("{}; cleanup also failed: {e}", original.cause),
        },
    }
}

/// Error for a program that exited unsuccessfully, quoting stderr, or stdout if stderr is empty.
/// Exits 124 and 137 come from `timeout`.
pub(crate) fn failure(
    op: &'static str,
    status: ExitStatus,
    stdout: &[u8],
    stderr: &[u8],
) -> PortError {
    let hint = if matches!(status, ExitStatus::Code(124 | 137)) {
        " (timed out)"
    } else {
        ""
    };
    let message = String::from_utf8_lossy(if stderr.trim_ascii().is_empty() {
        stdout
    } else {
        stderr
    });
    PortError {
        op,
        cause: format!("{status:?}{hint}: {}", message.trim()),
    }
}

/// `pkill -f` patterns for a sandbox's QEMU, shim and virtiofsd. The bracketed first letter keeps
/// a pattern from matching its own command line (or the `timeout` wrapper running it).
fn kata_patterns(id: &AgentId) -> [String; 3] {
    [
        format!("[s]andbox-{id},"),
        format!("[c]ontainerd-shim-kata-v2.* -id {id}( |$)"),
        format!("[s]hared/sandboxes/{id}/shared"),
    ]
}

fn remove_dir_if_present(op: &'static str, dir: &Path) -> Result<(), PortError> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(PortError {
            op,
            cause: format!("rm {}: {e}", dir.display()),
        }),
        _ => Ok(()),
    }
}

/// Agent ids in `ctr task ls` output (`TASK PID STATUS`, after a header) whose task has not
/// stopped. `UNKNOWN` means the shim is gone, so the VM is too. Non-agent ids are skipped.
fn live_tasks(out: &str) -> Vec<AgentId> {
    out.lines()
        .skip(1)
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let (task, status) = (cols.next()?, cols.nth(1)?);
            let live = !matches!(status, "STOPPED" | "UNKNOWN");
            live.then(|| AgentId::parse(task).ok()).flatten()
        })
        .collect()
}

/// Whether a `ctr` failure says the thing it was asked to remove no longer exists.
fn is_already_gone(cause: &str) -> bool {
    cause.contains("not found")
}

pub(crate) fn read_all(file: &mut dyn platform::fs::File) -> platform::error::Result<Vec<u8>> {
    read_capped(file, usize::MAX).map(Output::whole)
}

/// What was read from a pipe: all of it, or more than the cap allowed (and nothing kept).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Output {
    Whole(Vec<u8>),
    Over,
}

impl Output {
    /// The bytes, or none when over the cap (only reachable with a finite cap).
    fn whole(self) -> Vec<u8> {
        match self {
            Output::Whole(bytes) => bytes,
            Output::Over => Vec::new(),
        }
    }
}

/// Read `file` to its end, or stop once more than `cap` bytes came (holding at most `cap` plus
/// one read's worth).
pub(crate) fn read_capped(
    file: &mut dyn platform::fs::File,
    cap: usize,
) -> platform::error::Result<Output> {
    let (mut out, mut buf) = (Vec::new(), [0u8; 4096]);
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(Output::Whole(out));
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > cap {
            return Ok(Output::Over);
        }
    }
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

impl<S: Spawner> Runtime for CtrRuntime<S> {
    fn create(&self, id: &AgentId, boot: &Boot) -> Result<(), PortError> {
        let dir = self.workspace(id);
        self.make_volume("create", &dir)?;
        if let Some((uid, gid)) = self.cfg.workspace_owner {
            std::os::unix::fs::chown(&dir, Some(uid), Some(gid)).map_err(|e| PortError {
                op: "create",
                cause: format!("chown {}: {e}", dir.display()),
            })?;
        }
        self.boot("create", id, &dir, boot)
    }

    // Pause stops the VM rather than freezing it (`ctr task pause`): a frozen Kata VM keeps its
    // memory, and nothing could bring it back after a host reboot. Resume boots a fresh VM.
    fn pause(&self, id: &AgentId) -> Result<(), PortError> {
        self.stop("pause", id)
    }

    fn resume(&self, id: &AgentId, boot: &Boot) -> Result<(), PortError> {
        let dir = self.workspace(id);
        if !dir.is_dir() {
            return Err(PortError {
                op: "resume",
                cause: format!("workspace {} is missing", dir.display()),
            });
        }
        self.boot("resume", id, &dir, boot)
    }

    fn destroy(&self, id: &AgentId, purge: bool) -> Result<(), PortError> {
        // Already gone counts as done, so destroy can be retried after a crash or reboot.
        self.stop("destroy", id)?;
        if purge {
            self.remove_volume("destroy", &self.workspace(id))?;
        }
        Ok(())
    }

    fn running(&self) -> Result<Vec<AgentId>, PortError> {
        let out = self.ctr_output("reconcile", &os(&["task", "ls"]))?;
        Ok(live_tasks(&String::from_utf8_lossy(&out)))
    }
}

impl<S: Spawner> CtrRuntime<S> {
    fn start_container(
        &self,
        op: &'static str,
        id: &AgentId,
        dir: &Path,
        net: Option<&Network>,
        boot: &Boot,
    ) -> Result<(), PortError> {
        let env_file =
            EnvFile::write(&self.cfg.env_dir, id, boot).map_err(|cause| PortError { op, cause })?;
        let workspace = format!(
            "type=bind,src={},dst={WORKSPACE_MOUNT},options=rbind:rw",
            dir.display()
        );
        let mut args = vec![
            "run".to_owned(),
            "-d".to_owned(),
            "--runtime".to_owned(),
            KATA.to_owned(),
            "--mount".to_owned(),
            workspace,
            "--hostname".to_owned(),
            id.to_string(),
            "--cgroup".to_owned(),
            self.cgroup_path(id),
        ];
        if let Some(net) = net {
            args.extend([
                "--with-ns".to_owned(),
                format!("network:{}", net.netns(id).display()),
                "--mount".to_owned(),
                format!(
                    "type=bind,src={},dst=/etc/resolv.conf,options=rbind:ro",
                    net.resolv_conf.display()
                ),
            ]);
        }
        if let Some(file) = &env_file {
            args.extend(["--env-file".to_owned(), file.0.display().to_string()]);
        }
        if let Some(mib) = boot.memory_mib() {
            args.extend([
                "--annotation".to_owned(),
                format!("{MEMORY_ANNOTATION}={mib}"),
            ]);
        }
        let image = boot.image().map_or(self.cfg.image.as_str(), |i| i.as_str());
        args.extend([image.to_owned(), id.to_string()]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // `env_file` is removed when this returns, whatever `ctr` did.
        self.ctr(op, &os(&args))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use platform::process::{Child, ExitStatus, GroupHandle};
    use platform_mock::process::SpawnRecord;
    use platform_mock::MockSpawner;

    use super::*;

    type Log = Arc<Mutex<Vec<SpawnRecord>>>;

    const PLUGIN: &str = "/fake/cni/bridge";

    fn tmp() -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("ac-ctr-{}-{n}", std::process::id()))
    }

    fn mock(ctr: ExitStatus, plugin: ExitStatus) -> MockSpawner {
        MockSpawner::new()
            .script("ctr", ctr)
            .script("ip", ExitStatus::Code(0))
            .script("sh", plugin)
            // 1 is pkill's "nothing matched", which cleanup must accept.
            .script("pkill", ExitStatus::Code(1))
            .script("timeout", ExitStatus::Code(0))
            .script("btrfs", ExitStatus::Code(0))
    }

    fn cfg(root: &Path) -> CtrConfig {
        CtrConfig {
            ctr_bin: "ctr".into(),
            namespace: "agents".into(),
            image: "agent:latest".into(),
            workspace_root: root.to_path_buf(),
            checkpoint_root: root.join("checkpoints"),
            backup_root: root.join("backups"),
            btrfs_bin: "btrfs".into(),
            env_dir: root.join("boot"),
            workspace_owner: None,
            network: None,
            vc_root: root.join("vc"),
            task_root: root.join("task"),
            command_timeout: None,
            trace: false,
            limits: AgentLimits::default(),
            default_guest_mib: None,
            cgroup_root: root.join("cgroup"),
        }
    }

    fn rt_with(ctr: ExitStatus, plugin: ExitStatus) -> (CtrRuntime<MockSpawner>, Log, PathBuf) {
        let root = tmp();
        let spawner = mock(ctr, plugin);
        let log = Arc::clone(&spawner.spawned);
        (CtrRuntime::new(spawner, cfg(&root)), log, root)
    }

    fn rt(status: ExitStatus) -> (CtrRuntime<MockSpawner>, Log, PathBuf) {
        rt_with(status, ExitStatus::Code(0))
    }

    /// A runtime with a network whose config files and netns dir live under `root`.
    fn rt_net(ctr: ExitStatus, plugin: ExitStatus) -> (CtrRuntime<MockSpawner>, Log, PathBuf) {
        let (mut rt, log, root) = rt_with(ctr, plugin);
        with_network(&mut rt.cfg, &root);
        (rt, log, root)
    }

    fn with_network(cfg: &mut CtrConfig, root: &Path) {
        let mut net = Network::defaults(&root.join("etc")).unwrap_or_else(|e| panic!("{e}"));
        net.plugin = PathBuf::from(PLUGIN);
        net.netns_dir = root.join("netns");
        let _ = std::fs::create_dir_all(&net.netns_dir);
        cfg.network = Some(net);
    }

    /// `ctr run` is scripted by `run`, commands before it by `ok` and after it (the cleanup) by
    /// `after`; one log for all.
    struct RunFails {
        ok: MockSpawner,
        run: MockSpawner,
        after: MockSpawner,
        ran: std::sync::atomic::AtomicBool,
        log: Log,
    }

    impl Spawner for RunFails {
        fn spawn(&self, cmd: &Command) -> platform::error::Result<Box<dyn Child>> {
            let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
            log.push(SpawnRecord::from(cmd));
            if cmd.argv.iter().any(|a| a == "run") {
                self.ran.store(true, Ordering::Relaxed);
                return self.run.spawn(cmd);
            }
            if self.ran.load(Ordering::Relaxed) {
                return self.after.spawn(cmd);
            }
            self.ok.spawn(cmd)
        }

        fn resolve(&self, program: &OsStr) -> platform::error::Result<OsString> {
            self.ok.resolve(program)
        }

        fn adopt(&self, pid: u32) -> platform::error::Result<Box<dyn GroupHandle>> {
            self.ok.adopt(pid)
        }

        fn is_alive(&self, pid: u32) -> platform::error::Result<bool> {
            self.ok.is_alive(pid)
        }

        fn is_zombie(&self, pid: u32) -> platform::error::Result<bool> {
            self.ok.is_zombie(pid)
        }
    }

    fn run_fails(run: ExitStatus, pkill: ExitStatus) -> RunFails {
        RunFails {
            ok: mock(ExitStatus::Code(0), ExitStatus::Code(0)),
            run: MockSpawner::new().script("ctr", run).script("timeout", run),
            after: mock(ExitStatus::Code(0), ExitStatus::Code(0)).script("pkill", pkill),
            ran: Default::default(),
            log: Log::default(),
        }
    }

    /// A networked runtime whose `ctr run` exits with `run` (also when wrapped in `timeout`) and
    /// whose cleanup `pkill` exits with `pkill`, with a netns and Kata state dirs left behind as
    /// a real failed start leaves them.
    fn rt_run_fails(run: ExitStatus, pkill: ExitStatus) -> (CtrRuntime<RunFails>, Log, PathBuf) {
        let root = tmp();
        let spawner = run_fails(run, pkill);
        let log = Arc::clone(&spawner.log);
        let mut cfg = cfg(&root);
        with_network(&mut cfg, &root);
        let _ = std::fs::write(root.join("netns/ac-a1"), "");
        for kind in ["vm", "sbs"] {
            let _ = std::fs::create_dir_all(root.join("vc").join(kind).join("a1"));
        }
        let _ = std::fs::create_dir_all(root.join("task/agents/a1/rootfs"));
        (CtrRuntime::new(spawner, cfg), log, root)
    }

    fn id() -> AgentId {
        AgentId::parse("a1").unwrap_or_else(|e| panic!("{e}"))
    }

    fn programs(log: &Log) -> Vec<String> {
        let log = log.lock().unwrap_or_else(|e| e.into_inner());
        log.iter()
            .map(|r| r.program.to_string_lossy().into_owned())
            .collect()
    }

    fn argv(log: &Log) -> Vec<Vec<String>> {
        let log = log.lock().unwrap_or_else(|e| e.into_inner());
        log.iter()
            .map(|r| {
                r.argv
                    .iter()
                    .map(|a| a.to_string_lossy().into_owned())
                    .collect()
            })
            .collect()
    }

    fn env_of(log: &Log, index: usize, key: &str) -> Option<String> {
        let log = log.lock().unwrap_or_else(|e| e.into_inner());
        match &log.get(index)?.env {
            EnvSpec::Explicit(m) => m
                .get(OsStr::new(key))
                .map(|v| v.to_string_lossy().into_owned()),
            EnvSpec::Inherit => None,
        }
    }

    #[test]
    fn probe_is_a_held_stdin_exec_stopped_after_its_budget() {
        let (rt, log, root) = rt(ExitStatus::Code(0));
        assert!(rt.probe(&id(), Duration::from_secs(2)));
        let (calls, progs) = (argv(&log), programs(&log));
        assert_eq!(progs, ["timeout"]);
        assert_eq!(
            calls[0][..10],
            ["-s", "TERM", "-k", "3", "2", "ctr", "-n", "agents", "task", "exec"]
        );
        assert!(calls[0][11].starts_with("acprobe-a1-"), "{:?}", calls[0]);
        assert_eq!(calls[0][12..], ["a1", "true"]);
        let log = log.lock().unwrap_or_else(|e| e.into_inner());
        assert!(matches!(
            log[0].stdin,
            platform_mock::process::StdioKind::Pipe
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn kill_exec_clients_patterns_match_only_ctr() {
        let (rt, log, root) = rt(ExitStatus::Code(0));
        assert!(rt.kill_exec_clients(&id(), true).is_ok());
        assert!(rt.kill_exec_clients(&id(), false).is_ok());
        let calls = argv(&log);
        assert_eq!(
            calls[0],
            [
                "-KILL",
                "-f",
                "^([^ ]*/)?ctr .* task exec --exec-id (acprobe|acview|acexec)-a1-"
            ]
        );
        assert_eq!(
            calls[1],
            [
                "-KILL",
                "-f",
                "^([^ ]*/)?ctr .* task exec --exec-id [^ ]+ a1( |$)"
            ]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn create_runs_kata_with_workspace_mount() {
        let (rt, log, root) = rt(ExitStatus::Code(0));
        assert!(rt.create(&id(), &Boot::default()).is_ok());
        let calls = argv(&log);
        assert_eq!(
            &calls[5][..6],
            ["-n", "agents", "run", "-d", "--runtime", KATA]
        );
        assert!(calls[5].iter().any(|a| a.contains("dst=/workspace")));
        assert!(!calls[5].iter().any(|a| a == "--with-ns"));
        assert!(calls[5].windows(2).any(|w| w == ["--hostname", "a1"]));
        assert_eq!(calls[5].last().map(String::as_str), Some("a1"));
        assert!(root.join("a1").is_dir());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Limits of 1.5 cores, 2560 MiB and 20 GiB, and the sandbox cgroup Kata would make, holding
    /// `procs`.
    fn limited(rt: &mut CtrRuntime<MockSpawner>, root: &Path, procs: &str) -> PathBuf {
        rt.cfg.limits = AgentLimits {
            cpus: ac_domain::Cpus::parse("1.5").ok(),
            memory_mib: Some(2560),
            disk_gib: None,
        };
        let cg = root.join("cgroup/agents/kata_a1");
        let _ = std::fs::create_dir_all(&cg);
        let _ = std::fs::write(cg.join("cgroup.procs"), procs);
        cg
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    #[test]
    fn create_names_the_cgroup_parent_and_limits_nothing_by_default() {
        let (rt, log, root) = rt(ExitStatus::Code(0));
        assert!(rt.create(&id(), &Boot::default()).is_ok());
        assert!(argv(&log)[5]
            .windows(2)
            .any(|w| w == ["--cgroup", "/agents/a1"]));
        assert!(!root.join("cgroup").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cpu_and_memory_limits_go_on_the_sandbox_cgroup_after_start() {
        let (mut rt, log, root) = rt(ExitStatus::Code(0));
        let cg = limited(&mut rt, &root, "13401\n13411\n");
        assert!(rt.create(&id(), &Boot::default()).is_ok());
        assert_eq!(read(&cg.join("cpu.max")), "150000 100000");
        assert_eq!(read(&cg.join("memory.max")), (2560u64 << 20).to_string());
        assert_eq!(
            read(&root.join("cgroup/agents/cgroup.subtree_control")),
            "+cpu +memory"
        );
        assert_eq!(programs(&log).last().map(String::as_str), Some("ctr"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_sized_boot_names_its_memory_and_scales_the_overhead() {
        let (mut rt, log, root) = rt(ExitStatus::Code(0));
        let cg = limited(&mut rt, &root, "13401\n");
        rt.cfg.default_guest_mib = Some(2048);
        assert!(rt
            .create(&id(), &Boot::default().with_memory(Some(6144)))
            .is_ok());
        let run = argv(&log)
            .into_iter()
            .find(|a| a.iter().any(|x| x == "run"))
            .unwrap_or_default();
        let want = format!("{MEMORY_ANNOTATION}=6144");
        assert!(
            run.windows(2).any(|w| w == ["--annotation", want.as_str()]),
            "{run:?}"
        );
        // 2560 for a 2048 guest is 512 over it; a 6144 guest gets 3 x that: 7680.
        assert_eq!(read(&cg.join("memory.max")), (7680u64 << 20).to_string());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_sized_boot_without_the_default_size_is_refused_under_a_memory_limit() {
        let (mut rt, _log, root) = rt(ExitStatus::Code(0));
        let cg = limited(&mut rt, &root, "13401\n");
        let err = rt
            .create(&id(), &Boot::default().with_memory(Some(6144)))
            .err();
        let cause = err.map(|e| e.cause).unwrap_or_default();
        assert!(cause.contains("default_guest_mib"), "{cause}");
        assert!(!cg.join("memory.max").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_default_boot_has_no_annotation() {
        let (rt, log, root) = rt(ExitStatus::Code(0));
        assert!(rt.create(&id(), &Boot::default()).is_ok());
        assert!(!argv(&log).iter().flatten().any(|a| a == "--annotation"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_empty_or_missing_cgroup_fails_the_boot_and_undoes_it() {
        for procs in [Some(""), None] {
            let (mut rt, log, root) = rt(ExitStatus::Code(0));
            let cg = limited(&mut rt, &root, procs.unwrap_or_default());
            if procs.is_none() {
                let _ = std::fs::remove_dir_all(&cg);
            }
            let err = rt.create(&id(), &Boot::default()).err();
            let cause = err.map(|e| e.cause).unwrap_or_default();
            assert!(cause.contains("sandbox_cgroup_only = true"), "{cause}");
            assert!(!cg.join("cpu.max").exists());
            // The VM that started is stopped: its task force-deleted, then pkill, after `ctr run`.
            let calls = argv(&log);
            let progs = programs(&log);
            let run = calls.iter().position(|a| a.iter().any(|x| x == "run"));
            let after = run.map_or(0, |r| r + 1);
            assert!(calls[after..]
                .iter()
                .any(|a| a.windows(2).any(|w| w == ["delete", "--force"])));
            assert!(run.is_some() && progs[after..].iter().any(|p| p == "pkill"));
            let _ = std::fs::remove_dir_all(root);
        }
    }

    /// PR #58 review: a failed task delete must not skip killing the VM or detaching its network;
    /// each is observed on its own after `ctr run`.
    #[test]
    fn a_failed_task_delete_still_kills_a_started_vm_that_got_no_limits() {
        let spawner = RunFails {
            after: mock(ExitStatus::Code(1), ExitStatus::Code(0)),
            ..run_fails(ExitStatus::Code(0), ExitStatus::Code(0))
        };
        let log = Arc::clone(&spawner.log);
        let root = tmp();
        let mut cfg = cfg(&root);
        with_network(&mut cfg, &root);
        // The namespace a started VM holds (the mocked `ip netns add` makes none).
        let _ = std::fs::write(root.join("netns/ac-a1"), "");
        let mut rt = CtrRuntime::new(spawner, cfg);
        rt.cfg.limits.memory_mib = Some(2560);
        let err = rt.create(&id(), &Boot::default()).err();
        let cause = err.map(|e| e.cause).unwrap_or_default();
        assert!(cause.contains("cleanup also failed"), "{cause}");
        let progs = programs(&log);
        let run = argv(&log).iter().position(|a| a.iter().any(|x| x == "run"));
        let after = run.map_or(usize::MAX, |r| r + 1);
        assert!(
            progs
                .get(after..)
                .is_some_and(|p| p.iter().any(|p| p == "pkill")),
            "VM not killed: {progs:?}"
        );
        let del =
            (after..progs.len()).any(|i| env_of(&log, i, "CNI_COMMAND").as_deref() == Some("DEL"));
        assert!(del, "network not detached: {progs:?}");
        let ns_del = argv(&log).get(after..).is_some_and(|a| {
            a.iter()
                .any(|a| a.windows(2).any(|w| w == ["netns", "del"]))
        });
        assert!(ns_del, "namespace not deleted: {:?}", argv(&log));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn disk_limit_sets_a_quota_on_the_subvolume_before_start() {
        let (mut rt, log, root) = rt(ExitStatus::Code(0));
        rt.cfg.limits.disk_gib = Some(20);
        rt.disk = snap::Disk {
            btrfs: |_| Ok(true),
            subvolume: |_| Ok(true),
        };
        let _ = std::fs::create_dir_all(root.join("a1"));
        assert!(rt.create(&id(), &Boot::default()).is_ok());
        let calls = argv(&log);
        let quota = calls
            .iter()
            .position(|a| a.first().is_some_and(|p| p == "qgroup"));
        let run = calls.iter().position(|a| a.iter().any(|x| x == "run"));
        assert!(quota < run && quota.is_some(), "{calls:?}");
        let ws = root.join("a1").display().to_string();
        assert_eq!(
            calls[quota.unwrap_or_default()],
            ["qgroup", "limit", "21474836480", ws.as_str()]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn no_disk_limit_clears_an_old_quota_on_a_subvolume() {
        let (mut rt, log, root) = rt(ExitStatus::Code(0));
        rt.disk = snap::Disk {
            btrfs: |_| Ok(true),
            subvolume: |_| Ok(true),
        };
        let _ = std::fs::create_dir_all(root.join("a1"));
        assert!(rt.create(&id(), &Boot::default()).is_ok());
        let ws = root.join("a1").display().to_string();
        assert!(
            argv(&log).contains(
                &["qgroup", "limit", "none", ws.as_str()]
                    .map(String::from)
                    .to_vec()
            ),
            "{:?}",
            argv(&log)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn disk_limit_refuses_a_plain_directory_workspace_before_booting() {
        let (mut rt, log, root) = rt(ExitStatus::Code(0));
        rt.cfg.limits.disk_gib = Some(20);
        let err = rt.resume(&id(), &Boot::default()).err();
        assert!(err.is_some(), "no workspace at all");
        let _ = std::fs::create_dir_all(root.join("a1"));
        let cause = rt
            .resume(&id(), &Boot::default())
            .err()
            .map(|e| e.cause)
            .unwrap_or_default();
        assert!(cause.contains("ac-ctl workspace migrate"), "{cause}");
        assert!(!argv(&log).iter().any(|a| a.iter().any(|x| x == "run")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn create_removes_a_stale_container_and_snapshot_first() {
        let (rt, log, root) = rt(ExitStatus::Code(0));
        assert!(rt.create(&id(), &Boot::default()).is_ok());
        let calls = argv(&log);
        assert_eq!(calls[0][2..], ["container", "delete", "a1"]);
        assert_eq!(calls[1][2..], ["snapshots", "rm", "a1"]);
        assert_eq!(calls.len(), 6);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn stale_removal_failure_stops_create() {
        let (rt, log, root) = rt_net(ExitStatus::Code(1), ExitStatus::Code(0));
        assert_eq!(
            rt.create(&id(), &Boot::default()).err().map(|e| e.op),
            Some("create")
        );
        assert_eq!(programs(&log), ["ctr"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn owner_is_applied_to_the_workspace() {
        use std::os::unix::fs::MetadataExt;
        let (mut rt, _, root) = rt(ExitStatus::Code(0));
        let _ = std::fs::create_dir_all(&root);
        let meta = std::fs::metadata(&root).unwrap_or_else(|e| panic!("{e}"));
        rt.cfg.workspace_owner = Some((meta.uid(), meta.gid()));
        assert!(rt.create(&id(), &Boot::default()).is_ok());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn network_create_makes_namespace_attaches_cni_then_starts_in_it() {
        let (rt, log, root) = rt_net(ExitStatus::Code(0), ExitStatus::Code(0));
        assert!(rt.create(&id(), &Boot::default()).is_ok());
        // A DEL first releases any lease a reboot left behind; no namespace, so no `ip netns del`.
        assert_eq!(
            programs(&log),
            ["ctr", "ctr", "pkill", "pkill", "pkill", "sh", "ip", "sh", "ctr"]
        );
        assert_eq!(env_of(&log, 5, "CNI_COMMAND").as_deref(), Some("DEL"));
        let cni_args = &argv(&log)[7];
        assert_eq!(cni_args[2], PLUGIN);
        assert!(cni_args[3].ends_with("cni-agents.json"));
        assert_eq!(argv(&log)[6], ["netns", "add", "ac-a1"]);
        assert_eq!(env_of(&log, 7, "CNI_COMMAND").as_deref(), Some("ADD"));
        assert_eq!(env_of(&log, 7, "CNI_CONTAINERID").as_deref(), Some("a1"));
        assert_eq!(env_of(&log, 7, "CNI_IFNAME").as_deref(), Some("eth0"));
        assert_eq!(env_of(&log, 7, "CNI_PATH").as_deref(), Some("/fake/cni"));
        let ns = root.join("netns/ac-a1").display().to_string();
        assert_eq!(env_of(&log, 7, "CNI_NETNS").as_deref(), Some(ns.as_str()));
        let ctr = &argv(&log)[8];
        let at = ctr
            .iter()
            .position(|a| a == "--with-ns")
            .unwrap_or(usize::MAX);
        assert_eq!(
            ctr.get(at + 1).map(String::as_str),
            Some(format!("network:{ns}").as_str())
        );
        assert!(ctr
            .iter()
            .any(|a| a.contains("dst=/etc/resolv.conf,options=rbind:ro")));
        assert_eq!(ctr.last().map(String::as_str), Some("a1"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cni_failure_never_starts_the_container() {
        let (rt, log, root) = rt_net(ExitStatus::Code(0), ExitStatus::Code(1));
        let err = rt.create(&id(), &Boot::default()).err();
        assert_eq!(err.map(|e| e.op), Some("create"));
        // The plugin fails on the first call, the DEL that clears stale leases.
        assert_eq!(
            programs(&log),
            ["ctr", "ctr", "pkill", "pkill", "pkill", "sh"]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn start_failure_kills_kata_leftovers_and_undoes_everything() {
        let (rt, log, root) = rt_run_fails(ExitStatus::Code(1), ExitStatus::Code(1));
        assert_eq!(
            rt.create(&id(), &Boot::default()).err().map(|e| e.op),
            Some("create")
        );
        assert_eq!(
            programs(&log),
            [
                "ctr", "ctr", "pkill", "pkill", "pkill", "sh", "ip", "ip", "sh", "ctr", "pkill",
                "pkill", "pkill", "ctr", "ctr", "sh", "ip"
            ]
        );
        let calls = argv(&log);
        // The namespace the fixture left behind is removed before a fresh one is added.
        assert_eq!(env_of(&log, 5, "CNI_COMMAND").as_deref(), Some("DEL"));
        assert_eq!(calls[6], ["netns", "del", "ac-a1"]);
        assert_eq!(calls[7], ["netns", "add", "ac-a1"]);
        assert_eq!(calls[10], ["-KILL", "-f", "[s]andbox-a1,"]);
        assert_eq!(calls[11][2], "[c]ontainerd-shim-kata-v2.* -id a1( |$)");
        assert_eq!(calls[12][2], "[s]hared/sandboxes/a1/shared");
        assert_eq!(calls[13][2..], ["container", "delete", "a1"]);
        assert_eq!(calls[14][2..], ["snapshots", "rm", "a1"]);
        assert_eq!(env_of(&log, 15, "CNI_COMMAND").as_deref(), Some("DEL"));
        assert_eq!(calls[16], ["netns", "del", "ac-a1"]);
        assert!(!root.join("vc/vm/a1").exists() && !root.join("vc/sbs/a1").exists());
        assert!(!root.join("task/agents/a1").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_bundle_with_a_non_empty_rootfs_is_left_alone() {
        let (rt, _, root) = rt(ExitStatus::Code(0));
        let rootfs = root.join("task/agents/a1/rootfs");
        let _ = std::fs::create_dir_all(rootfs.join("etc"));
        let err = rt.pause(&id()).err().map(|e| e.cause).unwrap_or_default();
        assert!(err.contains("rootfs"), "{err}");
        assert!(rootfs.join("etc").is_dir());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn start_timeout_is_reported_and_cleaned_up() {
        let (mut rt, log, root) = rt_run_fails(ExitStatus::Code(124), ExitStatus::Code(1));
        rt.cfg.command_timeout = Some(Duration::from_secs(30));
        let err = rt
            .create(&id(), &Boot::default())
            .err()
            .map(|e| e.cause)
            .unwrap_or_default();
        assert!(
            err.contains("timed out") && !err.contains("cleanup"),
            "{err}"
        );
        let killed = argv(&log).iter().filter(|a| a[2] == "pkill").count();
        assert_eq!(killed, 6);
        assert!(!root.join("vc/vm/a1").exists() && !root.join("vc/sbs/a1").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn failed_cleanup_is_reported_and_the_network_still_comes_down() {
        let (rt, log, root) = rt_run_fails(ExitStatus::Code(1), ExitStatus::Code(2));
        let err = rt
            .create(&id(), &Boot::default())
            .err()
            .map(|e| e.cause)
            .unwrap_or_default();
        assert!(err.contains("cleanup also failed"), "{err}");
        assert_eq!(programs(&log)[10..], ["pkill", "ctr", "ctr", "sh", "ip"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn kata_patterns_never_match_their_own_command_line() {
        for pattern in kata_patterns(&id()) {
            let head: String = pattern
                .chars()
                .filter(|c| !"[]".contains(*c))
                .take(8)
                .collect();
            assert!(!pattern.contains(&head), "{pattern}");
        }
    }

    #[test]
    fn default_network_config_is_written_once() {
        let dir = tmp();
        let net = Network::defaults(&dir).unwrap_or_else(|e| panic!("{e}"));
        let resolv = std::fs::read_to_string(&net.resolv_conf).unwrap_or_default();
        assert!(resolv.contains("No DNS") && !resolv.contains("nameserver"));
        assert!(std::fs::read_to_string(&net.config)
            .unwrap_or_default()
            .contains("\"bridge\": \"acbr0\""));
        let _ = std::fs::write(&net.resolv_conf, "nameserver 10.0.0.1\n");
        let again = Network::defaults(&dir).unwrap_or_else(|e| panic!("{e}"));
        assert!(std::fs::read_to_string(again.resolv_conf)
            .unwrap_or_default()
            .contains("10.0.0.1"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pause_stops_the_vm_and_keeps_the_workspace() {
        let (rt, log, root) = rt_net(ExitStatus::Code(0), ExitStatus::Code(0));
        let _ = std::fs::create_dir_all(root.join("a1"));
        let _ = std::fs::write(root.join("netns/ac-a1"), "");
        let _ = std::fs::create_dir_all(root.join("vc/vm/a1"));
        assert!(rt.pause(&id()).is_ok());
        assert_eq!(
            programs(&log),
            ["ctr", "ctr", "pkill", "pkill", "pkill", "sh", "ip"]
        );
        let calls = argv(&log);
        assert_eq!(calls[0][2..], ["task", "delete", "--force", "a1"]);
        assert_eq!(calls[1][2..], ["container", "delete", "a1"]);
        assert_eq!(env_of(&log, 5, "CNI_COMMAND").as_deref(), Some("DEL"));
        assert!(!root.join("vc/vm/a1").exists());
        assert!(root.join("a1").is_dir());
        let _ = std::fs::remove_dir_all(root);
    }

    const URL: &str =
        "http://a1:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef@10.89.0.1:3128";

    /// Records every command and, while `ctr run` runs, the `--env-file` it names: its mode,
    /// its text and its directory's mode.
    struct Peek<S> {
        inner: S,
        seen: Arc<Mutex<Option<(u32, String, u32)>>>,
    }

    impl<S: Spawner> Spawner for Peek<S> {
        fn spawn(&self, cmd: &Command) -> platform::error::Result<Box<dyn Child>> {
            let at = cmd.argv.iter().position(|a| a == "--env-file");
            if let Some(path) = at.and_then(|i| cmd.argv.get(i + 1)).map(PathBuf::from) {
                let mode =
                    |p: &Path| std::fs::metadata(p).map_or(0, |m| m.permissions().mode() & 0o7777);
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let dir = path.parent().map_or(0, mode);
                *self.seen.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((mode(&path), text, dir));
            }
            self.inner.spawn(cmd)
        }

        fn resolve(&self, program: &OsStr) -> platform::error::Result<OsString> {
            self.inner.resolve(program)
        }

        fn adopt(&self, pid: u32) -> platform::error::Result<Box<dyn GroupHandle>> {
            self.inner.adopt(pid)
        }

        fn is_alive(&self, pid: u32) -> platform::error::Result<bool> {
            self.inner.is_alive(pid)
        }

        fn is_zombie(&self, pid: u32) -> platform::error::Result<bool> {
            self.inner.is_zombie(pid)
        }
    }

    fn credential() -> Boot {
        ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
            .into_iter()
            .fold(Boot::default(), |b, k| b.with_env(k, URL.to_owned()))
    }

    /// The secret goes to `ctr run --env-file` in a 0600 file under a 0700 directory, removed
    /// once `ctr run` returns, and appears in no command's argv or environment.
    #[test]
    fn the_boot_environment_never_reaches_an_argv() {
        for (status, resume) in [(0, false), (0, true), (1, false)] {
            let root = tmp();
            let _ = std::fs::create_dir_all(root.join("a1"));
            let seen = Arc::default();
            let mut cfg = cfg(&root);
            with_network(&mut cfg, &root);
            let boot = |rt: &dyn Runtime| match resume {
                true => rt.resume(&id(), &credential()),
                false => rt.create(&id(), &credential()),
            };
            // `ctr run` itself fails in the last case (the cleanup after it succeeds).
            let (done, log) = if status == 0 {
                let inner = mock(ExitStatus::Code(0), ExitStatus::Code(0));
                let log = Arc::clone(&inner.spawned);
                (
                    boot(&CtrRuntime::new(
                        Peek {
                            inner,
                            seen: Arc::clone(&seen),
                        },
                        cfg,
                    )),
                    log,
                )
            } else {
                let inner = run_fails(ExitStatus::Code(1), ExitStatus::Code(0));
                let log = Arc::clone(&inner.log);
                (
                    boot(&CtrRuntime::new(
                        Peek {
                            inner,
                            seen: Arc::clone(&seen),
                        },
                        cfg,
                    )),
                    log,
                )
            };
            assert_eq!(done.is_ok(), status == 0, "{done:?}");
            let records = log.lock().unwrap_or_else(|e| e.into_inner());
            let secret = &URL[10..74];
            for r in records.iter() {
                assert!(
                    r.argv.iter().all(|a| !a.to_string_lossy().contains(secret)),
                    "{:?}",
                    r.argv
                );
                if let EnvSpec::Explicit(env) = &r.env {
                    assert!(env.values().all(|v| !v.to_string_lossy().contains(secret)));
                }
            }
            let run = records
                .iter()
                .find(|r| r.argv.iter().any(|a| a == "run"))
                .map(|r| r.argv.clone())
                .unwrap_or_default();
            let path = root.join("boot/a1.env");
            assert!(run
                .windows(2)
                .any(|w| w[0] == "--env-file" && w[1] == path.as_os_str()));
            let want = format!(
                "HTTPS_PROXY={URL}\nhttps_proxy={URL}\nHTTP_PROXY={URL}\nhttp_proxy={URL}\n"
            );
            let peeked = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
            assert_eq!(peeked, Some((0o600, want, 0o700)));
            assert!(!path.exists(), "removed after ctr run");
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn an_empty_boot_has_no_env_file_and_a_bad_value_is_refused() {
        let (rt, log, root) = rt(ExitStatus::Code(0));
        assert!(rt.create(&id(), &Boot::default()).is_ok());
        assert!(argv(&log)
            .iter()
            .all(|a| !a.iter().any(|x| x == "--env-file")));
        assert!(!root.join("boot").exists());
        let bad = Boot::default().with_env("X", "a\nY=b".into());
        let err = rt
            .create(&id(), &bad)
            .err()
            .map(|e| e.cause)
            .unwrap_or_default();
        assert!(err.contains("refused"), "{err}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn resume_boots_a_fresh_vm_on_the_kept_workspace() {
        let (rt, log, root) = rt_net(ExitStatus::Code(0), ExitStatus::Code(0));
        let _ = std::fs::create_dir_all(root.join("a1"));
        assert!(rt.resume(&id(), &Boot::default()).is_ok());
        assert_eq!(
            programs(&log),
            ["ctr", "ctr", "pkill", "pkill", "pkill", "sh", "ip", "sh", "ctr"]
        );
        let run = &argv(&log)[8];
        assert_eq!(run[2..4], ["run", "-d"]);
        assert_eq!(
            run[run.len() - 2..],
            ["agent:latest", "a1"],
            "no image named: the default"
        );
        let src = format!("src={}", root.join("a1").display());
        assert!(run.iter().any(|a| a.contains(&src)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_boot_naming_an_image_runs_it_instead_of_the_default() {
        let (rt, log, root) = rt_net(ExitStatus::Code(0), ExitStatus::Code(0));
        let _ = std::fs::create_dir_all(root.join("a1"));
        let desktop =
            ac_domain::ImageRef::parse("agent-desktop:latest").unwrap_or_else(|e| panic!("{e}"));
        assert!(rt
            .resume(&id(), &Boot::default().with_image(Some(desktop)))
            .is_ok());
        let run = &argv(&log)[8];
        assert_eq!(run[run.len() - 2..], ["agent-desktop:latest", "a1"]);
        assert!(!run.iter().any(|a| a == "agent:latest"), "{run:?}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn resume_without_a_workspace_is_refused_before_any_command() {
        let (rt, log, root) = rt(ExitStatus::Code(0));
        let err = rt.resume(&id(), &Boot::default()).err();
        assert_eq!(err.map(|e| e.op), Some("resume"));
        assert!(programs(&log).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn purge_deletes_task_container_and_volume() {
        let (rt, log, root) = rt(ExitStatus::Code(0));
        let _ = std::fs::create_dir_all(root.join("a1"));
        assert!(rt.destroy(&id(), true).is_ok());
        let calls = argv(&log);
        assert_eq!(calls[0][2..], ["task", "delete", "--force", "a1"]);
        assert_eq!(calls[1][2..], ["container", "delete", "a1"]);
        assert!(!root.join("a1").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn destroy_keeps_the_volume_unless_purged() {
        let (rt, _, root) = rt(ExitStatus::Code(0));
        let _ = std::fs::create_dir_all(root.join("a1"));
        assert!(rt.destroy(&id(), false).is_ok());
        assert!(root.join("a1").is_dir());
        assert!(rt.destroy(&id(), true).is_ok());
        assert!(!root.join("a1").exists());
        // Purging again, with the volume already gone, is still success.
        assert!(rt.destroy(&id(), true).is_ok());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn destroy_detaches_the_network_when_the_namespace_exists() {
        let (rt, log, root) = rt_net(ExitStatus::Code(0), ExitStatus::Code(0));
        let _ = std::fs::create_dir_all(root.join("a1"));
        let _ = std::fs::write(root.join("netns/ac-a1"), "");
        assert!(rt.destroy(&id(), false).is_ok());
        assert_eq!(
            programs(&log),
            ["ctr", "ctr", "pkill", "pkill", "pkill", "sh", "ip"]
        );
        assert_eq!(env_of(&log, 5, "CNI_COMMAND").as_deref(), Some("DEL"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn destroy_without_a_namespace_still_releases_the_lease() {
        let (rt, log, root) = rt_net(ExitStatus::Code(0), ExitStatus::Code(0));
        let _ = std::fs::create_dir_all(root.join("a1"));
        assert!(rt.destroy(&id(), false).is_ok());
        assert_eq!(
            programs(&log),
            ["ctr", "ctr", "pkill", "pkill", "pkill", "sh"]
        );
        assert_eq!(env_of(&log, 5, "CNI_COMMAND").as_deref(), Some("DEL"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn commands_are_wrapped_in_timeout_when_configured() {
        let (mut rt, log, _) = rt(ExitStatus::Code(0));
        rt.cfg.command_timeout = Some(Duration::from_secs(30));
        assert!(rt.pause(&id()).is_ok());
        assert!(programs(&log).iter().all(|p| p == "timeout"));
        assert_eq!(
            argv(&log)[0],
            [
                "--kill-after=5",
                "30",
                "ctr",
                "-n",
                "agents",
                "task",
                "delete",
                "--force",
                "a1"
            ]
        );
    }

    #[test]
    fn timeout_exit_is_reported_as_a_timeout() {
        let (mut rt, _, _) = rt(ExitStatus::Code(0));
        rt.cfg.command_timeout = Some(Duration::from_secs(1));
        let spawner = MockSpawner::new().script("timeout", ExitStatus::Code(124));
        let slow = CtrRuntime::new(spawner, rt.cfg.clone());
        let err = slow.pause(&id()).err().map(|e| e.cause).unwrap_or_default();
        assert!(err.contains("timed out"), "{err}");
    }

    #[test]
    fn running_lists_agents_with_a_live_task() {
        let out =
            "TASK    PID      STATUS    \na1      20972    RUNNING\nb2      0        STOPPED\n\
                   c3      7        PAUSED\nd4      0        UNKNOWN\nNOT_AN_ID 9 RUNNING\n";
        let spawner = MockSpawner::new().script_with_output("ctr", ExitStatus::Code(0), out);
        let rt = CtrRuntime::new(spawner, cfg(&tmp()));
        let live = rt.running().unwrap_or_else(|e| panic!("{e}"));
        let names: Vec<&str> = live.iter().map(AgentId::as_str).collect();
        assert_eq!(names, ["a1", "c3"]);
        assert!(live_tasks("TASK    PID      STATUS    \n").is_empty());
    }

    #[test]
    fn running_fails_when_ctr_does() {
        let (rt, log, _) = rt(ExitStatus::Code(1));
        assert_eq!(rt.running().err().map(|e| e.op), Some("reconcile"));
        assert_eq!(argv(&log)[0][2..], ["task", "ls"]);
    }

    #[test]
    fn failure_quotes_stdout_when_stderr_is_empty() {
        let cni = br#"{"code": 999, "msg": "duplicate allocation is not allowed"}"#;
        let e = failure("resume", ExitStatus::Code(1), cni, b"\n");
        assert!(e.cause.contains("duplicate allocation"), "{}", e.cause);
        let e = failure("resume", ExitStatus::Code(1), b"ignored", b"real error");
        assert_eq!(e.cause, "Code(1): real error");
    }

    #[test]
    fn already_gone_is_recognised() {
        assert!(is_already_gone(
            "Code(1): ctr: no running task found: task a1 not found"
        ));
        assert!(is_already_gone(
            r#"Code(1): container "a1" in namespace "agents": not found"#
        ));
        assert!(is_already_gone(
            r#"Code(1): ctr: failed to remove "a1": snapshot a1 does not exist: not found"#
        ));
        assert!(!is_already_gone("Code(1): permission denied"));
    }

    #[test]
    fn nonzero_exit_is_an_error_and_stops_destroy() {
        let (rt, log, _) = rt(ExitStatus::Code(1));
        let err = rt.destroy(&id(), false).err().map(|e| e.op);
        assert_eq!(err, Some("destroy"));
        assert_eq!(argv(&log).len(), 1);
    }
}
