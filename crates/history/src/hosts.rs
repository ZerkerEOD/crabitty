//! The marked computers: the SSH Manager's published host list, read
//! from its data folder as a caller without a plugin host reads it
//! ([`directory::path`], [`directory::read_file`]): hostile input, bounded
//! and cleaned there, never followed through a link.

use std::path::Path;

use crabitty_plugin_audit_log::directory::{self, DirHost, Directory};

/// The SSH Manager's list under the application's data folder
/// `data_root` (an empty list without a note when it was never written).
pub fn read(data_root: &Path) -> Directory {
    directory::read_file(&directory::path(data_root))
}

/// The marked computers of `dir`, in its order.
pub fn marked(dir: &Directory) -> Vec<&DirHost> {
    dir.marked().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_read_from_the_ssh_managers_own_folder() {
        // Broken, the command would look for marked computers somewhere
        // the SSH Manager never writes, and always find none.
        let root = std::env::temp_dir().join(format!(
            "history-hosts-{}-{}",
            std::process::id(),
            crabitty_plugin_audit_log::runinfo::random_id()
        ));
        assert_eq!(read(&root), Directory::default());
        let p = directory::path(&root);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let text = format!(
            "{} 1\nprox1\tlab\t\tgpu\t1\tprox1,prox1.lan\t\nbox\t\t\t\t0\tbox\t\n",
            directory::header_word()
        );
        std::fs::write(&p, text).unwrap();
        let d = read(&root);
        let m: Vec<&str> = marked(&d).iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(m, vec!["prox1"]);
        assert_eq!(d.hosts.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
