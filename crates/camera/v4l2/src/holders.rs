//! Which processes have a device node open, for a node the driver says is busy.

use std::fmt;
use std::path::Path;

/// A process with a node open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    /// The process's name, as the kernel has it (15 bytes at most).
    pub name: String,
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pid {} ({}", self.pid, self.name)?;
        if self.pid == std::process::id() {
            f.write_str(", this process")?;
        }
        f.write_str(")")
    }
}

/// The processes that have the node at `path` open, as far as this process may look: another
/// user's open files are not readable without privilege. Reads `/proc`; opens no device.
pub fn holders(path: &Path) -> Vec<Holder> {
    let node = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut found: Vec<Holder> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|pid| has_open(*pid, &node))
        .map(|pid: u32| Holder {
            pid,
            name: std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .map_or_else(|_| "?".to_string(), |name| name.trim().to_string()),
        })
        .collect();
    for i in 1..found.len() {
        let mut j = i;
        while j > 0 && found[j].pid < found[j - 1].pid {
            found.swap(j, j - 1);
            j -= 1;
        }
    }
    found
}

/// Whether process `pid` has `node` open: its descriptors' links, which name the node without
/// touching it.
fn has_open(pid: u32, node: &Path) -> bool {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|open| open == node))
}

/// Who holds the node at `path`, in words.
pub(crate) fn held_by(path: &Path) -> String {
    let holders = holders(path);
    if holders.is_empty() {
        return format!(
            "no process this one may look into has {} open",
            path.display()
        );
    }
    let named: Vec<String> = holders.iter().map(Holder::to_string).collect();
    format!("{} is open in {}", path.display(), named.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_this_process_has_open_names_this_process_and_no_one_once_closed() {
        let path = std::env::temp_dir().join(format!("styx-holders-{}", std::process::id()));
        let file = std::fs::File::create(&path).expect("a file");
        let found = holders(&path);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].pid, std::process::id());
        let said = held_by(&path);
        assert!(
            said.starts_with(&format!("{} is open in pid ", path.display()))
                && said.ends_with(", this process)"),
            "{said}"
        );
        drop(file);
        assert_eq!(holders(&path), []);
        assert!(held_by(&path).starts_with("no process"));
        std::fs::remove_file(&path).expect("remove the file");
    }
}
