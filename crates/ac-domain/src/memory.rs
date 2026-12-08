//! Per-agent guest memory sizes (ADR-033). The operator names the sizes a create may ask for
//! (`AC_MEMORY_SIZES`, `<name>=<MiB>`); the chosen size is recorded in MiB when the agent is
//! created and reused by every resume and fork. An agent with no record has the host's default
//! guest. The record is a plain-text file, one `<agent-id> <MiB>` line per agent, sorted by id.

use std::collections::BTreeMap;
use std::fmt;

use crate::AgentId;

/// Smallest size a list may name, in MiB: below it Claude Code alone does not fit (sizing.md).
pub const MIN_MIB: u64 = 1024;

/// Every agent's recorded guest size, in MiB.
pub type Sizes = BTreeMap<String, u64>;

/// The operator's named sizes (`AC_MEMORY_SIZES`), name to MiB.
pub type SizeList = BTreeMap<String, u64>;

/// A line of the record file that is not `<agent-id> <MiB>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadSizeLine(pub usize);

impl fmt::Display for BadSizeLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "memory record line {} is not `<agent-id> <MiB>`", self.0)
    }
}

impl std::error::Error for BadSizeLine {}

/// The record file: one `<agent-id> <MiB>` line per agent, sorted by id.
pub fn render(sizes: &Sizes) -> String {
    sizes
        .iter()
        .map(|(id, mib)| format!("{id} {mib}\n"))
        .collect()
}

/// Read a record file written by [`render`]; blank lines are skipped.
pub fn parse(text: &str) -> Result<Sizes, BadSizeLine> {
    let mut out = Sizes::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let bad = || BadSizeLine(i + 1);
        let (id, mib) = line.split_once(' ').ok_or_else(bad)?;
        let id = AgentId::parse(id).map_err(|_| bad())?;
        let mib = mib.parse::<u64>().ok().filter(|m| *m > 0).ok_or_else(bad)?;
        out.insert(id.to_string(), mib);
    }
    Ok(out)
}

/// Parse `AC_MEMORY_SIZES`: comma-separated `<name>=<MiB>`, each name following the agent-id
/// rule, each size at least [`MIN_MIB`]. Empty text is an empty list. [`check_kata`] checks the
/// list against the host.
pub fn parse_list(text: &str) -> Result<SizeList, String> {
    let mut out = SizeList::new();
    for pair in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (name, mib) = pair
            .split_once('=')
            .ok_or_else(|| format!("{pair:?} is not <name>=<MiB>"))?;
        crate::id::check(name).map_err(|e| format!("size name {name:?}: {e}"))?;
        let mib: u64 = mib
            .parse()
            .map_err(|_| format!("size {name:?}: {mib:?} is not a whole number of MiB"))?;
        if mib < MIN_MIB {
            return Err(format!("size {name:?}: {mib} MiB is below {MIN_MIB}"));
        }
        if out.insert(name.to_owned(), mib).is_some() {
            return Err(format!("size name {name:?} is listed twice"));
        }
    }
    Ok(out)
}

/// The annotation key Kata's `enable_annotations` patterns are matched against.
pub const ANNOTATION_KEY: &str = "default_memory";

/// What the host's Kata configuration lets a sized guest be (ADR-033): the `default_memory`
/// annotation must be allowed (`enable_annotations`), and a size may not pass
/// `default_maxmemory` when that is set. Checked for the named list at startup and for every
/// recorded size before a resume or fork changes anything, since a restore, a removed name or a
/// lower maximum can leave a record the host can no longer boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ceiling(Result<Option<u64>, String>);

impl Ceiling {
    /// Read from Kata's `configuration.toml`. A file that does not parse refuses every size.
    pub fn from_kata(toml: &str) -> Self {
        Self(allowed_max(toml))
    }

    /// No size can boot, for `reason` (such as an unreadable Kata configuration).
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self(Err(reason.into()))
    }

    /// Whether a guest of `mib` can boot here; the error says why not.
    pub fn check(&self, mib: u64) -> Result<(), String> {
        match &self.0 {
            Err(why) => Err(why.clone()),
            Ok(Some(max)) if mib > *max => Err(format!(
                "{mib} MiB is above Kata's default_maxmemory = {max}"
            )),
            Ok(_) => Ok(()),
        }
    }

    /// Refuse a named list holding a size that cannot boot here. An empty list needs nothing.
    pub fn check_list(&self, sizes: &SizeList) -> Result<(), String> {
        for (name, mib) in sizes {
            self.check(*mib)
                .map_err(|e| format!("AC_MEMORY_SIZES: {name}={mib}: {e}"))?;
        }
        Ok(())
    }
}

/// Kata's `default_maxmemory` (`None`: unset), once the annotation is known to be allowed.
fn allowed_max(toml: &str) -> Result<Option<u64>, String> {
    let kata = crate::tune::facts::kata(toml)?;
    let patterns = match &kata.enable_annotations {
        Some(raw) => crate::tune::facts::string_list(raw)
            .map_err(|e| format!("Kata's enable_annotations: {e}"))?,
        None => Vec::new(),
    };
    if !patterns.iter().any(|p| allows(p)) {
        return Err(format!(
            "a sized guest needs Kata to allow the {ANNOTATION_KEY} annotation: add \
             \"{ANNOTATION_KEY}\" to enable_annotations in [hypervisor.qemu] (now {patterns:?})"
        ));
    }
    Ok(kata.default_maxmemory.filter(|m| *m > 0))
}

/// Refuse sizes the host's Kata `configuration.toml` (`toml`) cannot boot ([`Ceiling`]). An
/// empty list needs nothing, not even a readable file.
pub fn check_kata(toml: &str, sizes: &SizeList) -> Result<(), String> {
    if sizes.is_empty() {
        return Ok(());
    }
    Ceiling::from_kata(toml).check_list(sizes)
}

/// Whether one `enable_annotations` pattern lets [`ANNOTATION_KEY`] through. Kata matches each
/// pattern as an unanchored regular expression; without a regex engine this accepts `.*` and
/// any plain-text pattern found in the key, and refuses other regular expressions (the error
/// asks for the plain key, which always works).
fn allows(pattern: &str) -> bool {
    let plain = !pattern.chars().any(|c| "\\^$.|?*+()[]{}".contains(c));
    pattern == ".*" || (plain && ANNOTATION_KEY.contains(pattern))
}

/// `memory.max` for a guest of `guest_mib` when the configured limit `limit_mib` was set for
/// guests of `default_mib`: the overhead above the guest grows in proportion to it (ADR-033), so
/// a 3x guest gets 3x the page-cache room. Unchanged: a guest no bigger than the default, a
/// zero `default_mib` (nothing to scale from) and an unlimited `u64::MAX` all return the
/// configured limit. A limit at or below `default_mib` has no overhead to scale, so a bigger
/// guest gets exactly its own size.
pub fn limit_for(limit_mib: u64, default_mib: u64, guest_mib: u64) -> u64 {
    if guest_mib <= default_mib || default_mib == 0 || limit_mib == u64::MAX {
        return limit_mib;
    }
    let overhead = u128::from(limit_mib.saturating_sub(default_mib));
    let scaled = overhead * u128::from(guest_mib) / u128::from(default_mib);
    u64::try_from(u128::from(guest_mib) + scaled).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_round_trips_sorted() {
        let mut all = Sizes::new();
        all.insert("r1".into(), 6144);
        all.insert("a1".into(), 4096);
        let text = render(&all);
        assert_eq!(text, "a1 4096\nr1 6144\n");
        assert_eq!(parse(&text), Ok(all));
        assert_eq!(parse("\n"), Ok(Sizes::new()));
    }

    #[test]
    fn bad_record_lines_are_named() {
        assert_eq!(parse("a1 4096\nnospace\n"), Err(BadSizeLine(2)));
        assert_eq!(parse("A1 4096\n"), Err(BadSizeLine(1)));
        assert_eq!(parse("a1 0\n"), Err(BadSizeLine(1)));
        assert_eq!(parse("a1 4G\n"), Err(BadSizeLine(1)));
        assert_eq!(parse("a1 1 2\n"), Err(BadSizeLine(1)));
    }

    #[test]
    fn list_parses_and_refuses() {
        let list = parse_list(" big=6144 , huge=8192").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(list.get("big"), Some(&6144));
        assert_eq!(list.len(), 2);
        assert_eq!(parse_list(""), Ok(SizeList::new()));
        for bad in ["big", "Big=6144", "big=6G", "big=512", "b=2048,b=4096"] {
            assert!(parse_list(bad).is_err(), "{bad:?}");
        }
    }

    fn kata(body: &str) -> String {
        format!("[hypervisor.qemu]\npath = \"/usr/bin/qemu\"\n{body}\n[agent.kata]\n")
    }

    #[test]
    fn kata_must_allow_the_annotation_and_fit_maxmemory() {
        let big = parse_list("big=6144").unwrap_or_else(|e| panic!("{e}"));
        let fedora = kata("enable_annotations = [\".*\"]\ndefault_maxmemory = 8192");
        assert_eq!(check_kata(&fedora, &big), Ok(()));
        assert_eq!(
            check_kata(&kata("enable_annotations = [\"default_memory\"]"), &big),
            Ok(())
        );
        assert_eq!(
            check_kata(&kata("enable_annotations = ['memory', \"x\"]"), &big),
            Ok(())
        );
        for refused in [
            "",
            "enable_annotations = []",
            "enable_annotations = [\"default_vcpus\"]",
            "enable_annotations = [\"^default_m.*\"]",
        ] {
            let e = check_kata(&kata(refused), &big);
            assert!(
                e.as_ref().is_err_and(|e| e.contains("enable_annotations")),
                "{refused:?}: {e:?}"
            );
        }
        let small_max = kata("enable_annotations = [\".*\"]\ndefault_maxmemory = 4096");
        let e = check_kata(&small_max, &big);
        assert!(e.as_ref().is_err_and(|e| e.contains("big=6144")), "{e:?}");
        assert_eq!(
            check_kata("", &SizeList::new()),
            Ok(()),
            "no sizes: nothing to check"
        );
        let multi = kata("enable_annotations = [\n  \".*\",\n]");
        assert!(
            check_kata(&multi, &big).is_err(),
            "a split array is not read"
        );
    }

    #[test]
    fn ceiling_checks_one_size() {
        let fits = Ceiling::from_kata(&kata(
            "enable_annotations = [\".*\"]\ndefault_maxmemory = 8192",
        ));
        assert_eq!(fits.check(6144), Ok(()));
        assert_eq!(fits.check(8192), Ok(()));
        assert!(fits
            .check(8193)
            .is_err_and(|e| e.contains("default_maxmemory = 8192")));
        let no_max = Ceiling::from_kata(&kata("enable_annotations = [\".*\"]"));
        assert_eq!(no_max.check(65536), Ok(()));
        let off = Ceiling::from_kata(&kata(""));
        assert!(off
            .check(2048)
            .is_err_and(|e| e.contains("enable_annotations")));
        let gone = Ceiling::unavailable("kata.toml: not found");
        assert_eq!(gone.check(2048), Err("kata.toml: not found".to_owned()));
        assert_eq!(
            gone.check_list(&SizeList::new()),
            Ok(()),
            "nothing to refuse"
        );
    }

    #[test]
    fn a_bigger_guest_scales_its_overhead() {
        assert_eq!(limit_for(2560, 2048, 6144), 7680, "512 x 3 over 6144");
        assert_eq!(limit_for(2560, 2048, 4096), 5120);
        assert_eq!(limit_for(2560, 2048, 2048), 2560);
        assert_eq!(
            limit_for(2560, 2048, 1024),
            2560,
            "never below the configured limit"
        );
        assert_eq!(limit_for(u64::MAX, 0, 1), u64::MAX);
        assert_eq!(limit_for(2560, 0, 6144), 2560, "no default to scale from");
        assert_eq!(limit_for(2000, 2048, 6144), 6144, "no overhead, none added");
    }
}
