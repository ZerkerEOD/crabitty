//! The host list the SSH Manager publishes for the history search (plugins
//! spec 12.1.1): the file `shared/search-hosts` in its own data folder. The
//! host hands it to bundled plugins that declare the share
//! (`shares.read`); the command line reads the same file. Readers parse it
//! as hostile input.
//!
//! Format, version 1: a first line `<dir name>-search-hosts 1`, then one
//! line per host with seven fields separated by tabs:
//!
//! `alias  group  env  tags  marked  names  config-file`
//!
//! - `group`: the group the person gave the host (for a host of a WSL
//!   distribution, `WSL <distro>` in front of it, as the host list shows
//!   it); `env`: `prod`, `stage`, `lab` or empty;
//! - `tags` and `names`: lists separated by commas; `names` are the alias
//!   and the `HostName` of the host's own block;
//! - `marked`: `0` or `1`, already resolved (the host's own search mark or
//!   its group's);
//! - `config-file`: the `ssh_config_file` setting's value, or empty.
//!
//! Inside a value a backslash is written `\\`, a tab `\t`, a line feed
//! `\n`, a carriage return `\r` and a comma `\,`; other control characters
//! are left out. An alias or a name that the alias rule refuses is left
//! out (a host whose alias is refused gets no line). Every host is listed,
//! marked or not; the lines of marked hosts come first, each part in the
//! order ssh reads the hosts, and the file stays within what a reader
//! takes (256 KiB, 10 000 host lines). It is written whole to a temporary
//! file in the same folder and renamed over the old one, so a reader sees
//! the old list or the new one, never a part.

use crate::host::Store;

/// The file in the plugin's data folder.
pub const FILE: &str = "shared/search-hosts";
/// The format's version (the number on the first line).
pub const VERSION: u32 = 1;
/// Largest file written: what `shares.read` serves.
pub const MAX_BYTES: usize = crabitty_plugin_rpc::hosts::MAX_SHARE_BYTES;
/// Most host lines written: what a reader takes.
pub const MAX_LINES: usize = 10_000;
/// Longest `config-file` written; a longer one is left empty.
pub const MAX_CONFIG_FILE: usize = 1024;

/// The first line, without its line feed.
pub fn header() -> String {
    format!("{}-search-hosts {VERSION}", crabitty_brand::DIR_NAME)
}

/// One host of the list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    /// The alias.
    pub alias: String,
    /// Its group, as described above.
    pub group: String,
    /// `prod`, `stage`, `lab` or empty.
    pub env: String,
    /// Its tags.
    pub tags: Vec<String>,
    /// In the history search.
    pub marked: bool,
    /// The alias and the host name.
    pub names: Vec<String>,
}

/// One value, escaped.
pub fn escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\t' => o.push_str("\\t"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            ',' => o.push_str("\\,"),
            c if c.is_control() => {}
            c => o.push(c),
        }
    }
    o
}

fn list<'a>(items: impl Iterator<Item = &'a String>) -> String {
    items.map(|i| escape(i)).collect::<Vec<_>>().join(",")
}

/// The file's bytes for `lines` (in the order ssh reads the hosts) and the
/// `ssh_config_file` setting's value.
pub fn render(lines: &[Line], config_file: &str) -> Vec<u8> {
    let mut out = header();
    out.push('\n');
    let cfg = if config_file.len() <= MAX_CONFIG_FILE {
        escape(config_file)
    } else {
        String::new()
    };
    let ordered = lines
        .iter()
        .filter(|l| l.marked)
        .chain(lines.iter().filter(|l| !l.marked));
    let mut written = 0;
    for l in ordered {
        if written >= MAX_LINES {
            break;
        }
        if crate::alias::validate(&l.alias).is_err() {
            continue;
        }
        let mut names: Vec<&String> = Vec::new();
        for n in &l.names {
            if crate::alias::validate(n).is_ok() && !names.contains(&n) {
                names.push(n);
            }
        }
        let line = format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{cfg}\n",
            escape(&l.alias),
            escape(&l.group),
            escape(&l.env),
            list(l.tags.iter()),
            u8::from(l.marked),
            list(names.into_iter()),
        );
        if out.len() + line.len() > MAX_BYTES {
            break;
        }
        out.push_str(&line);
        written += 1;
    }
    out.into_bytes()
}

/// Replaces the published file atomically (the store writes a temporary
/// file beside it and renames it).
pub fn write<S: Store + ?Sized>(store: &mut S, bytes: &[u8]) -> std::io::Result<()> {
    store.save(FILE, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{DirStore, MemStore};

    /// A reader for the tests: the fields of each host line, unescaped,
    /// with the two lists split on commas that are not escaped.
    fn read_back(bytes: &[u8]) -> (String, Vec<Vec<Vec<String>>>) {
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let mut lines = text.split_terminator('\n');
        let head = lines.next().unwrap().to_owned();
        let split = |field: &str| -> Vec<String> {
            let mut items = vec![String::new()];
            let mut it = field.chars();
            while let Some(c) = it.next() {
                match c {
                    '\\' => match it.next() {
                        Some('t') => items.last_mut().unwrap().push('\t'),
                        Some('n') => items.last_mut().unwrap().push('\n'),
                        Some('r') => items.last_mut().unwrap().push('\r'),
                        Some(x) => items.last_mut().unwrap().push(x),
                        None => {}
                    },
                    ',' => items.push(String::new()),
                    c => items.last_mut().unwrap().push(c),
                }
            }
            if items.len() == 1 && items[0].is_empty() {
                Vec::new()
            } else {
                items
            }
        };
        let rows = lines
            .map(|l| {
                let f: Vec<&str> = l.split('\t').collect();
                assert_eq!(f.len(), 7, "{l:?}");
                f.into_iter().map(split).collect()
            })
            .collect();
        (head, rows)
    }

    fn line(alias: &str, group: &str, marked: bool, names: &[&str]) -> Line {
        Line {
            alias: alias.into(),
            group: group.into(),
            env: String::new(),
            tags: Vec::new(),
            marked,
            names: names.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    /// Broken, this shows the published list in another shape than the
    /// audit log and the command line read: a field moved, a separator
    /// changed, an unmarked host missing, or marked hosts not first.
    #[test]
    fn the_exact_bytes_of_a_small_list() {
        let mut web = line("web", "Client A", true, &["web", "10.0.0.1"]);
        web.env = "prod".into();
        web.tags = vec!["a".into(), "b".into()];
        let db = line("db", "", false, &["db", "db.example", "db"]);
        let bytes = render(&[db, web], "/home/u/.ssh/other config");
        let expected = format!(
            "{}-search-hosts 1\n\
             web\tClient A\tprod\ta,b\t1\tweb,10.0.0.1\t/home/u/.ssh/other config\n\
             db\t\t\t\t0\tdb,db.example\t/home/u/.ssh/other config\n",
            crabitty_brand::DIR_NAME
        );
        assert_eq!(String::from_utf8(bytes).unwrap(), expected);
        // Nothing at all is still a valid list: the first line alone.
        assert_eq!(render(&[], ""), format!("{}\n", header()).into_bytes());
    }

    /// Broken, this shows a tab, line break, backslash or comma inside a
    /// value splitting a line or a list, a control character written, or
    /// a refused alias or name published.
    #[test]
    fn values_are_escaped_and_refused_names_left_out() {
        let mut l = line(
            "web",
            "a\tb\\c,d\ne\rf\u{7}g",
            true,
            &["web", "fe80::1", "%h", "a b", "-x", "ok.example"],
        );
        l.tags = vec!["x,y".into(), "z".into()];
        l.env = "lab".into();
        let bad = line("-oProxyCommand=x", "g", true, &["-oProxyCommand=x"]);
        let bytes = render(&[bad, l], "C:\\Users\\me\\cfg\twith tab");
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("\ta\\tb\\\\c\\,d\\ne\\rfg\t"), "{text:?}");
        assert!(!text.contains('\u{7}'));
        assert!(!text.contains("ProxyCommand"));
        let (head, rows) = read_back(&bytes);
        assert_eq!(head, header());
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r[0], ["web"]);
        // The escaped comma does not split the value.
        assert_eq!(r[1], ["a\tb\\c,d\ne\rfg"]);
        assert_eq!(r[3], ["x,y", "z"]);
        assert_eq!(r[4], ["1"]);
        assert_eq!(r[5], ["web", "ok.example"]);
        assert_eq!(r[6], ["C:\\Users\\me\\cfg\twith tab"]);
        // A config-file path too long to be one is left empty.
        let long = "/".repeat(MAX_CONFIG_FILE + 1);
        let (_, rows) = read_back(&render(&[line("a", "", false, &[])], &long));
        assert!(rows[0][6].is_empty());
    }

    /// Broken, this shows a list that a reader refuses whole (over 256 KiB
    /// or 10 000 lines), or marked hosts pushed out by unmarked ones.
    #[test]
    fn the_list_stays_within_what_a_reader_takes() {
        let many: Vec<Line> = (0..12_000)
            .map(|i| line(&format!("h{i:05}"), "", i == 11_999, &[]))
            .collect();
        let bytes = render(&many, "");
        let (_, rows) = read_back(&bytes);
        assert_eq!(rows.len(), MAX_LINES);
        assert_eq!(rows[0][0], ["h11999"], "the marked host comes first");
        let wide: Vec<Line> = (0..2_000)
            .map(|i| line(&format!("h{i:05}"), &"g".repeat(64), false, &[]))
            .map(|mut l| {
                l.tags = (0..16).map(|t| format!("{t}{}", "t".repeat(30))).collect();
                l
            })
            .collect();
        let bytes = render(&wide, "");
        assert!(bytes.len() <= MAX_BYTES);
        assert!(bytes.ends_with(b"\n"), "only whole lines");
        let (_, rows) = read_back(&bytes);
        assert!(rows.len() < 2_000 && !rows.is_empty());
    }

    /// Broken, this shows the list written somewhere a reader does not
    /// look, or under another name.
    #[test]
    fn it_is_written_to_the_shared_file() {
        let mut s = MemStore::default();
        write(&mut s, b"x").unwrap();
        assert_eq!(s.load("shared/search-hosts").as_deref(), Some(&b"x"[..]));
    }

    /// Broken, this shows a reader of the published file catching it half
    /// written (a partial or empty file), or a temporary file left beside
    /// it. Writes through the function the plugin uses, into a folder of
    /// its own, while another thread reads the file as fast as it can.
    #[test]
    fn replacing_never_shows_a_partial_file() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = std::env::temp_dir().join(format!("sshm-publish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = DirStore(dir.clone());
        let big: Vec<u8> = vec![b'A'; 200_000];
        let small: Vec<u8> = vec![b'B'; 30_000];
        write(&mut store, &big).unwrap();
        let path = dir.join("shared").join("search-hosts");
        let done = Arc::new(AtomicBool::new(false));
        let reader = {
            let (done, big, small, path) = (done.clone(), big.clone(), small.clone(), path.clone());
            std::thread::spawn(move || {
                let mut whole = 0u32;
                while !done.load(Ordering::Acquire) {
                    // A read that fails while the name is being replaced
                    // is not a partial file.
                    if let Ok(b) = std::fs::read(&path) {
                        assert!(
                            b == big || b == small,
                            "a partial file of {} bytes",
                            b.len()
                        );
                        whole += 1;
                    }
                }
                whole
            })
        };
        for i in 0..300 {
            write(&mut store, if i % 2 == 0 { &small } else { &big }).unwrap();
        }
        done.store(true, Ordering::Release);
        let reads = reader.join().expect("the reader saw only whole files");
        assert_eq!(std::fs::read(&path).unwrap(), big);
        let left: Vec<String> = std::fs::read_dir(dir.join("shared"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["search-hosts"]);
        let _ = std::fs::remove_dir_all(&dir);
        println!("{reads} whole reads while replacing");
    }
}
