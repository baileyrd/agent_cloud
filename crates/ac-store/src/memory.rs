//! [`MemorySizes`] as a plain-text file beside the image record (`<data>/state/memory`), in the
//! format of [`ac_domain::memory::render`]; written as a [`crate::record`] (ADR-033).

use std::path::{Path, PathBuf};

use ac_domain::memory::{self, Sizes};
use ac_domain::AgentId;
use ac_ports::{MemorySizes, PortError};

use crate::{err, record};

/// Where the record lives, under the data directory.
pub fn path(data: &Path) -> PathBuf {
    data.join("state").join(ac_domain::state::MEMORY)
}

/// The memory-size record file.
pub struct MemoryFile {
    path: PathBuf,
}

impl MemoryFile {
    /// The record at `path`; a missing file is an empty record.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl MemorySizes for MemoryFile {
    fn memory_mib(&self, id: &AgentId) -> Result<Option<u64>, PortError> {
        Ok(self.all()?.remove(id.as_str()))
    }

    fn all(&self) -> Result<Sizes, PortError> {
        let Some(text) = record::read(&self.path, "read memory sizes")? else {
            return Ok(Sizes::new());
        };
        memory::parse(&text)
            .map_err(|e| err("read memory sizes", format!("{}: {e}", self.path.display())))
    }

    fn set_memory_mib(&self, id: &AgentId, mib: Option<u64>) -> Result<(), PortError> {
        let mut all = self.all()?;
        if all.get(id.as_str()).copied() == mib {
            return Ok(());
        }
        match mib {
            Some(m) => all.insert(id.to_string(), m),
            None => all.remove(id.as_str()),
        };
        record::write(&self.path, "write memory sizes", &memory::render(&all))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::tmp;

    fn id(s: &str) -> AgentId {
        AgentId::parse(s).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn missing_file_is_empty_and_records_survive_a_new_handle() {
        let dir = tmp();
        let file = MemoryFile::new(path(&dir));
        assert_eq!(file.memory_mib(&id("r1")).ok(), Some(None));
        file.set_memory_mib(&id("r1"), Some(6144))
            .unwrap_or_else(|e| panic!("{e}"));
        file.set_memory_mib(&id("a1"), Some(4096))
            .unwrap_or_else(|e| panic!("{e}"));
        let again = MemoryFile::new(path(&dir));
        assert_eq!(again.memory_mib(&id("r1")).ok().flatten(), Some(6144));
        let text = std::fs::read_to_string(path(&dir)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(text, "a1 4096\nr1 6144\n");
        again
            .set_memory_mib(&id("r1"), None)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(file.memory_mib(&id("r1")).ok(), Some(None));
        assert_eq!(file.all().ok().map(|a| a.len()), Some(1));
    }

    #[test]
    fn a_corrupt_file_is_an_error_not_an_empty_record() {
        let dir = tmp();
        let p = path(&dir);
        std::fs::create_dir_all(p.parent().unwrap_or(&dir)).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(&p, "garbage\n").unwrap_or_else(|e| panic!("{e}"));
        let file = MemoryFile::new(p);
        assert!(file.memory_mib(&id("r1")).is_err());
        assert!(file.set_memory_mib(&id("r1"), None).is_err());
    }
}
