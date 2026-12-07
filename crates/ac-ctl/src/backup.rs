//! `ac-ctl backup`, `backups`, `restore-backup` and `restore-state` (ADR-021). The first three
//! never open the registry, so they run beside `ac-gateway`; a backup of every agent also copies
//! the control-plane state ([`crate::state`]), and `restore-state` needs the gateway stopped. A
//! backup and a restore hold `<data>/backup.lock` against each other.

use std::path::Path;
use std::time::Duration;

use ac_ctr::facts::{kata_sandboxes, HostRead, LinuxHost};
use ac_ctr::{CtrConfig, CtrRuntime};
use ac_domain::backup::{self, BackupId, Destination};
use ac_domain::{checkpoint, AgentId, Volume};
use ac_ports::Snapshots;
use platform_linux::LinuxSpawner;
use rusty_multimodal_db_engine::dir_lock::{DirLock, DirLockError};

use crate::args::{Backup, BackupOp};
use crate::state;

type Rt = CtrRuntime<LinuxSpawner>;

/// The adapter, for its volume operations only: no VM is started here.
fn runtime(b: &Backup) -> Rt {
    CtrRuntime::new(
        LinuxSpawner,
        CtrConfig {
            ctr_bin: "ctr".into(),
            namespace: "agents".into(),
            image: String::new(),
            workspace_root: b.workspaces.clone(),
            checkpoint_root: b.data.join("checkpoints"),
            backup_root: b.data.join("backups"),
            btrfs_bin: std::env::var("AC_BTRFS").unwrap_or_else(|_| "btrfs".to_owned()),
            env_dir: b.data.join("boot"),
            workspace_owner: None,
            network: None,
            vc_root: "/run/vc".into(),
            task_root: "/run/containerd/io.containerd.runtime.v2.task".into(),
            command_timeout: Some(Duration::from_secs(120)),
            trace: std::env::var_os("AC_TRACE").is_some(),
            limits: Default::default(),
            default_guest_mib: None,
            cgroup_root: "/sys/fs/cgroup".into(),
        },
    )
}

fn lock(data: &Path) -> Result<DirLock, String> {
    DirLock::acquire(data, "backup.lock").map_err(|e| match e {
        DirLockError::Held(_) => "another backup or restore-backup is running".to_owned(),
        e => format!("lock {}: {e}", data.display()),
    })
}

/// Run it; the exit code (0 ok, 1 something failed), or why it could not run at all.
pub fn run(b: &Backup, max_checkpoints: usize) -> Result<u8, String> {
    let rt = runtime(b);
    match &b.op {
        BackupOp::Send {
            agents,
            keep,
            full_every,
        } => {
            let _held = lock(&b.data)?;
            check_destination(&b.dest)?;
            let sent = send(&rt, &b.dest, agents, *keep, *full_every)?;
            match agents.is_empty() {
                true => Ok(sent.max(save_state(b, *keep))),
                false => Ok(sent),
            }
        }
        BackupOp::List(agent) => list(&rt, &b.dest, agent.as_ref()),
        BackupOp::RestoreState(wanted) => {
            let _held = lock(&b.data)?;
            let paths = state::Paths::from_env(&b.data);
            println!("{}", state::restore(&paths, &b.dest, wanted.as_ref())?);
            Ok(0)
        }
        BackupOp::Restore(id, wanted) => {
            let _held = lock(&b.data)?;
            restore(&rt, &b.dest, id, wanted.as_ref(), max_checkpoints)
        }
    }
}

/// Refuse a destination that is neither marked nor holds earlier backups (ADR-031): most likely
/// a share that is not mounted, whose empty mount point is on the host disk. One that holds
/// backups but no marker was set up before the marker existed: mark it and go ahead.
fn check_destination(dest: &Path) -> Result<(), String> {
    let marker = dest.join(backup::MARKER);
    match ac_ctr::backup::destination(dest).map_err(|e| e.to_string())? {
        Destination::Marked => Ok(()),
        Destination::Unmarked => {
            std::fs::write(&marker, b"").map_err(|e| format!("{}: {e}", marker.display()))?;
            println!("marked {} as a backup destination", dest.display());
            Ok(())
        }
        Destination::Empty => Err(format!(
            "{} holds no backups and no {}: is the share mounted? If it is, create the marker \
             once with `touch {}`",
            dest.display(),
            backup::MARKER,
            marker.display()
        )),
    }
}

/// Copy the control-plane state; 0, or 1 if it failed (reported here).
fn save_state(b: &Backup, keep: usize) -> u8 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let paths = state::Paths::from_env(&b.data);
    match state::save(&paths, &b.dest, keep, now) {
        Ok(s) => {
            if !s.files.contains(&ac_domain::state::TOKENS) {
                eprintln!(
                    "warning: no tokens file at {} (set AC_TOKENS if the gateway uses another path)",
                    paths.source(ac_domain::state::TOKENS).display()
                );
            }
            let pruned = match s.pruned {
                0 => String::new(),
                n => format!("; {n} older deleted"),
            };
            println!("state backed up {} ({}{pruned})", s.id, s.files.join(", "));
            0
        }
        Err(e) => {
            eprintln!("state not backed up: {e}");
            1
        }
    }
}

/// The agents to back up and what their workspaces are: those named, else every one there.
fn targets(rt: &Rt, named: &[AgentId]) -> Result<Vec<(AgentId, Volume)>, String> {
    if named.is_empty() {
        return rt.workspaces().map_err(|e| e.to_string());
    }
    named
        .iter()
        .map(|id| Ok((id.clone(), rt.volume(id).map_err(|e| e.to_string())?)))
        .collect()
}

fn send(
    rt: &Rt,
    dest: &Path,
    named: &[AgentId],
    keep: usize,
    full_every: usize,
) -> Result<u8, String> {
    let mut failed = false;
    for (id, volume) in targets(rt, named)? {
        let line = match volume {
            Volume::Subvolume => rt
                .backup(dest, &id, keep, full_every)
                .map(|s| {
                    let how = match &s.parent {
                        Some(p) => format!("incremental from {p}"),
                        None => "full".to_owned(),
                    };
                    let pruned = match s.pruned.len() {
                        0 => String::new(),
                        n => format!("; {n} older deleted"),
                    };
                    format!("{id} backed up {} ({how}, {}{pruned})", s.id, size(s.bytes))
                })
                .map_err(|e| e.to_string()),
            Volume::Directory => Err(format!(
                "its workspace is a plain directory; pause it and run `ac-ctl workspace \
                     migrate {id}`"
            )),
            Volume::Missing => Err("it has no workspace".to_owned()),
        };
        match line {
            Ok(line) => println!("{line}"),
            Err(e) => {
                failed = true;
                eprintln!("{id} not backed up: {e}");
            }
        }
    }
    Ok(u8::from(failed))
}

/// `bytes` for a person: KiB, MiB or GiB with one decimal.
fn size(bytes: u64) -> String {
    let units = [("GiB", 1u64 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)];
    match units.iter().find(|(_, n)| bytes >= *n) {
        Some((unit, n)) => format!("{:.1} {unit}", bytes as f64 / *n as f64),
        None => format!("{bytes} B"),
    }
}

/// Agent ids with a directory at `dest`.
fn agents_at(dest: &Path) -> Result<Vec<AgentId>, String> {
    let entries = std::fs::read_dir(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let mut ids: Vec<AgentId> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str().and_then(|n| AgentId::parse(n).ok()))
        .collect();
    ids.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    Ok(ids)
}

fn list(rt: &Rt, dest: &Path, agent: Option<&AgentId>) -> Result<u8, String> {
    let ids = match agent {
        Some(id) => vec![id.clone()],
        None => {
            for id in state::list(dest)? {
                println!("state {id}");
            }
            agents_at(dest)?
        }
    };
    for id in ids {
        let streams = rt.streams(dest, &id).map_err(|e| e.to_string())?;
        for b in backup::restorable(&streams) {
            let how = match streams
                .iter()
                .find(|s| s.id == b)
                .and_then(|s| s.parent.as_ref())
            {
                Some(p) => format!("incremental from {p}"),
                None => "full".to_owned(),
            };
            println!("{id} {b} {how}");
        }
    }
    Ok(0)
}

fn restore(
    rt: &Rt,
    dest: &Path,
    id: &AgentId,
    wanted: Option<&BackupId>,
    max_checkpoints: usize,
) -> Result<u8, String> {
    let all = rt.backups(dest, id).map_err(|e| e.to_string())?;
    let b = backup::pick(id, &all, wanted).map_err(|e| e.to_string())?;
    let running = kata_sandboxes(&LinuxHost::new(LinuxSpawner).cmdlines())
        .iter()
        .any(|s| s == id.as_str());
    let volume = rt.volume(id).map_err(|e| e.to_string())?;
    backup::check_restore(id, running, volume).map_err(|e| e.to_string())?;
    if volume == Volume::Subvolume {
        let count = rt.checkpoints(id).map_err(|e| e.to_string())?.len();
        checkpoint::check_room(id, count, max_checkpoints).map_err(|e| e.to_string())?;
    }
    match rt.restore_backup(dest, id, b).map_err(|e| e.to_string())? {
        Some(kept) => {
            println!("{id} restored backup {b}; the workspace it replaced is checkpoint {kept}")
        }
        None => println!(
            "{id} restored backup {b} as a new workspace; create (or resume) {id} to boot it"
        ),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn fresh(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ac-ctl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(dir.join("a1"));
        let _ = std::fs::create_dir_all(dir.join("_state"));
        dir
    }

    #[test]
    fn empty_agent_and_state_directories_are_refused_and_left_unmarked() {
        let dir = fresh("empty");
        let refused = check_destination(&dir).err().unwrap_or_default();
        assert!(refused.contains("is the share mounted?"), "{refused}");
        assert!(
            !dir.join(backup::MARKER).exists(),
            "no marker on a bare mount point"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_completed_legacy_destination_is_marked_once() {
        let dir = fresh("legacy");
        let _ = std::fs::write(dir.join("a1/20261125-033000.full.btrfs"), b"stream");
        assert_eq!(check_destination(&dir), Ok(()));
        assert!(dir.join(backup::MARKER).is_file());
        assert_eq!(check_destination(&dir), Ok(()), "marked now");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_fresh_destination_needs_the_marker_set_up() {
        let dir = std::env::temp_dir().join(format!("ac-ctl-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        assert!(check_destination(&dir).is_err());
        let _ = std::fs::write(dir.join(backup::MARKER), b"");
        assert_eq!(check_destination(&dir), Ok(()));
        let _ = std::fs::remove_dir_all(dir);
    }
}
