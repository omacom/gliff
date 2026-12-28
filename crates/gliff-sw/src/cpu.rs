//! How many physical cores this process can use, for sizing thread pools.

use std::collections::HashSet;

/// Physical cores available to this process. SMT siblings count once; where the
/// topology is unknown, every logical CPU counts as a core.
pub(crate) fn physical_cores() -> usize {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    // An offline CPU has no topology directory, so only online ones count.
    let siblings = std::fs::read_dir("/sys/devices/system/cpu")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|cpu| {
            std::fs::read_to_string(cpu.path().join("topology/thread_siblings_list")).ok()
        });
    cores_in(siblings).map_or(logical, |cores| cores.min(logical))
}

/// Count the distinct sibling sets, given each logical CPU's own.
fn cores_in(siblings: impl Iterator<Item = String>) -> Option<usize> {
    let cores = siblings.collect::<HashSet<_>>().len();
    (cores > 0).then_some(cores)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cores(siblings: &[&str]) -> Option<usize> {
        cores_in(siblings.iter().map(|s| s.to_string()))
    }

    #[test]
    fn smt_siblings_count_as_one_core() {
        assert_eq!(cores(&["0,2", "1,3", "0,2", "1,3"]), Some(2));
        assert_eq!(cores(&["0", "1", "2", "3"]), Some(4));
        // Hybrid: two SMT cores and two single-threaded ones.
        assert_eq!(cores(&["0-1", "0-1", "2-3", "2-3", "4", "5"]), Some(4));
        assert_eq!(cores(&[]), None);
    }
}
