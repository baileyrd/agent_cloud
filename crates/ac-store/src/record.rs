//! A small per-agent record file under `<data>/state/` (the image record, the memory-size record):
//! read whole, rewritten whole and atomically (temp file, fsync, rename, mode 0600). Its writers
//! are the process holding the data directory's lock (the gateway, or `ac-ctl` while the gateway
//! is stopped), so a read-modify-write cannot interleave with another process's.

use std::path::Path;

use ac_ports::PortError;

use crate::err;
use crate::mirror::make_private_dir;

/// The file's text; `None` when it does not exist (an empty record).
pub(crate) fn read(path: &Path, op: &'static str) -> Result<Option<String>, PortError> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(err(op, format!("{}: {e}", path.display()))),
    }
}

/// Replace the file with `text`, making its directory (0700) first.
pub(crate) fn write(path: &Path, op: &'static str, text: &str) -> Result<(), PortError> {
    if let Some(dir) = path.parent() {
        make_private_dir(dir).map_err(|e| err(op, e.cause))?;
    }
    rusty_atomic_file::write_private(path, text.as_bytes())
        .map_err(|e| err(op, format!("{}: {e}", path.display())))
}
