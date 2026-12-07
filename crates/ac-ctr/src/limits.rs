//! Per-agent limits (ADR-023) on each boot. Disk first: a btrfs quota on the workspace subvolume,
//! set before the VM starts and again on every boot, so an agent created before the limit, or
//! restored or migrated into a new subvolume, gets it too. CPU and memory once the VM runs:
//! `cpu.max` and `memory.max` on the sandbox's cgroup. `ctr run --cgroup /<namespace>/<id>` names
//! the parent; Kata (3.26, cgroupfs) makes `<namespace>/kata_<id>` beside it and, with
//! `sandbox_cgroup_only = true`, puts the shim, QEMU and virtiofsd there (seen on BaileyServ
//! 2026-10-29). A cgroup that holds no process is refused, never left unlimited.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use ac_domain::{AgentId, Volume};
use ac_ports::PortError;
use platform::process::Spawner;

use crate::CtrRuntime;

impl<S: Spawner> CtrRuntime<S> {
    /// What `ctr run --cgroup` gets: `/<namespace>/<id>`. Kata's sandbox cgroup goes beside it.
    pub(crate) fn cgroup_path(&self, id: &AgentId) -> String {
        format!("/{}/{id}", self.cfg.namespace)
    }

    /// The configured limits, or for a sized guest the same overhead above its size.
    fn limits_for(
        &self,
        op: &'static str,
        guest_mib: Option<u64>,
    ) -> Result<ac_domain::AgentLimits, PortError> {
        let limits = self.cfg.limits;
        let (Some(guest), Some(_)) = (guest_mib, limits.memory_mib) else {
            return Ok(limits);
        };
        let Some(default) = self.cfg.default_guest_mib else {
            return Err(PortError {
                op,
                cause: "a sized guest under AC_AGENT_MEMORY_MIB needs the default guest size \
                        (CtrConfig.default_guest_mib)"
                    .into(),
            });
        };
        Ok(limits.for_guest(default, guest))
    }

    fn cgroup_dir(&self, id: &AgentId) -> PathBuf {
        self.cfg
            .cgroup_root
            .join(&self.cfg.namespace)
            .join(format!("kata_{id}"))
    }

    /// Set the workspace's btrfs quota, if there is a disk limit (it needs a subvolume), else
    /// clear one an earlier boot set.
    pub(crate) fn limit_disk(&self, op: &'static str, dir: &Path) -> Result<(), PortError> {
        let Some(bytes) = self.cfg.limits.disk_bytes() else {
            return self.clear_disk_limit(op, dir);
        };
        if self.volume_at(op, dir)? != Volume::Subvolume {
            return Err(PortError {
                op,
                cause: format!(
                    "AC_AGENT_DISK_GIB needs a btrfs subvolume workspace and {} is not one \
                     (pause it and run ac-ctl workspace migrate)",
                    dir.display()
                ),
            });
        }
        self.qgroup_limit(op, &bytes.to_string(), dir)
            .map_err(|e| PortError {
                op,
                cause: format!(
                    "{}; if quotas are off, run btrfs quota enable --simple on the workspace \
                     filesystem",
                    e.cause
                ),
            })
    }

    /// No disk limit: drop any quota an earlier boot set, so unset means unlimited (#29). With
    /// quotas off there is none to drop, so a failure is logged, never fatal.
    fn clear_disk_limit(&self, op: &'static str, dir: &Path) -> Result<(), PortError> {
        if self.volume_at(op, dir)? != Volume::Subvolume {
            return Ok(());
        }
        if let Err(e) = self.qgroup_limit(op, "none", dir) {
            eprintln!(
                "ac-ctr: {op}: no disk limit; clearing a quota on {} failed (quotas off?): {}",
                dir.display(),
                e.cause
            );
        }
        Ok(())
    }

    fn qgroup_limit(&self, op: &'static str, size: &str, dir: &Path) -> Result<(), PortError> {
        let args = [
            OsStr::new("qgroup"),
            OsStr::new("limit"),
            OsStr::new(size),
            dir.as_os_str(),
        ];
        self.btrfs(op, &args)
    }

    /// Write `cpu.max` and `memory.max` on the running sandbox's cgroup, if either is limited. A
    /// guest of `guest_mib` (ADR-033) gets the default guest's memory overhead above its size.
    pub(crate) fn limit_cgroup(
        &self,
        op: &'static str,
        id: &AgentId,
        guest_mib: Option<u64>,
    ) -> Result<(), PortError> {
        let limits = &self.limits_for(op, guest_mib)?;
        if !limits.has_cgroup() {
            return Ok(());
        }
        let fail = |what: &str, path: &Path, e: std::io::Error| PortError {
            op,
            cause: format!("{what} {}: {e}", path.display()),
        };
        let dir = self.cgroup_dir(id);
        let control = dir
            .parent()
            .unwrap_or(&self.cfg.cgroup_root)
            .join("cgroup.subtree_control");
        std::fs::write(&control, limits.controllers())
            .map_err(|e| fail("enable controllers in", &control, e))?;
        let procs = dir.join("cgroup.procs");
        // Missing or empty, the hint is the same: Kata put the sandbox elsewhere.
        let held = match std::fs::read_to_string(&procs) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            read => read.map_err(|e| fail("read", &procs, e))?,
        };
        if held.trim().is_empty() {
            return Err(PortError {
                op,
                cause: format!(
                    "{} is missing or holds no process, so limits there would bind nothing: \
                     set sandbox_cgroup_only = true in Kata's [runtime] table",
                    dir.display()
                ),
            });
        }
        for (name, value) in limits.cgroup_files() {
            let file = dir.join(name);
            std::fs::write(&file, value).map_err(|e| fail("write", &file, e))?;
        }
        Ok(())
    }
}
