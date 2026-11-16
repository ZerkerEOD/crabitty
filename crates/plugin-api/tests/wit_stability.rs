//! API stability (plugins spec 6.10; `wit-frozen/README.md`): frozen WIT
//! files never change, and the live package is a semver-compatible
//! superset of every frozen version of the same major version.
//!
//! Nothing is frozen yet (the owner freezes 1.0.0 at the Phase 4 exit), so
//! the checks of the real directories pass trivially today; the checker
//! itself is exercised on the fixtures in `tests/wit-compat/`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use wit_parser::{Function, InterfaceId, PackageId, Resolve, Type, TypeDefKind, WorldItem};

/// The SHA-256 of every file of every frozen version: (version, file,
/// digest). Empty until the owner freezes 1.0.0; the README says how to
/// add a version.
const FROZEN: &[(&str, &str, &str)] = &[];

fn api_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The `.wit` files of a directory, sorted by name.
fn wit_files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&p).unwrap(),
            )
        })
        .collect();
    out.sort();
    out
}

/// Rule 1: the files of a frozen directory match the recorded digests.
fn check_frozen_digests(
    version: &str,
    dir: &Path,
    recorded: &[(&str, &str, &str)],
) -> Result<(), String> {
    let want: BTreeMap<&str, &str> = recorded
        .iter()
        .filter(|(v, _, _)| *v == version)
        .map(|(_, f, d)| (*f, *d))
        .collect();
    if want.is_empty() {
        return Err(format!(
            "wit-frozen/{version} has no recorded digests in FROZEN"
        ));
    }
    let have = wit_files(dir);
    let names: Vec<&str> = have.iter().map(|(n, _)| n.as_str()).collect();
    let want_names: Vec<&str> = want.keys().copied().collect();
    if names != want_names {
        return Err(format!(
            "wit-frozen/{version}: files {names:?}, recorded {want_names:?}"
        ));
    }
    for (name, bytes) in &have {
        let d = sha256_hex(bytes);
        if want[name.as_str()] != d {
            return Err(format!(
                "wit-frozen/{version}/{name} changed (sha256 {d}); a frozen file never changes"
            ));
        }
    }
    Ok(())
}

fn load(dir: &Path) -> (Resolve, PackageId) {
    let mut r = Resolve::default();
    let (pkg, _) = r
        .push_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e:?}", dir.display()));
    (r, pkg)
}

/// A canonical text of a type: named types by name and full definition,
/// so two definitions compare equal exactly when they are the same type.
fn render(r: &Resolve, ty: &Type) -> String {
    match ty {
        Type::Bool => "bool".into(),
        Type::U8 => "u8".into(),
        Type::U16 => "u16".into(),
        Type::U32 => "u32".into(),
        Type::U64 => "u64".into(),
        Type::S8 => "s8".into(),
        Type::S16 => "s16".into(),
        Type::S32 => "s32".into(),
        Type::S64 => "s64".into(),
        Type::F32 => "f32".into(),
        Type::F64 => "f64".into(),
        Type::Char => "char".into(),
        Type::String => "string".into(),
        Type::ErrorContext => "error-context".into(),
        Type::Id(id) => {
            let td = &r.types[*id];
            let body = render_kind(r, &td.kind);
            match &td.name {
                Some(n) => format!("{n}={body}"),
                None => body,
            }
        }
    }
}

fn opt(r: &Resolve, t: Option<&Type>) -> String {
    t.map_or_else(|| "_".into(), |t| render(r, t))
}

fn render_kind(r: &Resolve, k: &TypeDefKind) -> String {
    let join = |v: Vec<String>| v.join(",");
    match k {
        TypeDefKind::Record(x) => format!(
            "record{{{}}}",
            join(
                x.fields
                    .iter()
                    .map(|f| format!("{}:{}", f.name, render(r, &f.ty)))
                    .collect()
            )
        ),
        TypeDefKind::Resource => "resource".into(),
        TypeDefKind::Handle(h) => format!("{h:?}"),
        TypeDefKind::Flags(x) => format!(
            "flags{{{}}}",
            join(x.flags.iter().map(|f| f.name.clone()).collect())
        ),
        TypeDefKind::Tuple(x) => format!(
            "tuple<{}>",
            join(x.types.iter().map(|t| render(r, t)).collect())
        ),
        TypeDefKind::Variant(x) => format!(
            "variant{{{}}}",
            join(
                x.cases
                    .iter()
                    .map(|c| format!("{}({})", c.name, opt(r, c.ty.as_ref())))
                    .collect()
            )
        ),
        TypeDefKind::Enum(x) => format!(
            "enum{{{}}}",
            join(x.cases.iter().map(|c| c.name.clone()).collect())
        ),
        TypeDefKind::Option(t) => format!("option<{}>", render(r, t)),
        TypeDefKind::Result(x) => format!(
            "result<{},{}>",
            opt(r, x.ok.as_ref()),
            opt(r, x.err.as_ref())
        ),
        TypeDefKind::List(t) => format!("list<{}>", render(r, t)),
        TypeDefKind::Map(a, b) => format!("map<{},{}>", render(r, a), render(r, b)),
        TypeDefKind::FixedLengthList(t, n) => format!("list<{},{n}>", render(r, t)),
        TypeDefKind::Future(t) => format!("future<{}>", opt(r, t.as_ref())),
        TypeDefKind::Stream(t) => format!("stream<{}>", opt(r, t.as_ref())),
        TypeDefKind::Type(t) => render(r, t),
        TypeDefKind::Unknown => "unknown".into(),
    }
}

fn render_fn(r: &Resolve, f: &Function) -> String {
    format!(
        "{:?}({})->{}",
        f.kind,
        f.params
            .iter()
            .map(|p| format!("{}:{}", p.name, render(r, &p.ty)))
            .collect::<Vec<_>>()
            .join(","),
        opt(r, f.result.as_ref())
    )
}

/// An interface as name -> canonical text of each type and function.
fn interface_items(r: &Resolve, id: InterfaceId) -> BTreeMap<String, String> {
    let i = &r.interfaces[id];
    let mut out = BTreeMap::new();
    for (name, ty) in &i.types {
        out.insert(format!("type {name}"), render(r, &Type::Id(*ty)));
    }
    for (name, f) in &i.functions {
        // Function kinds carry type ids (resources): render the signature.
        out.insert(format!("func {name}"), render_fn(r, f));
    }
    out
}

fn world_item_name(r: &Resolve, key: &wit_parser::WorldKey, item: &WorldItem) -> String {
    match item {
        WorldItem::Interface { id, .. } => match r.interfaces[*id].name.as_deref() {
            Some(n) => format!("interface {n}"),
            None => format!("inline {}", r.name_world_key(key)),
        },
        WorldItem::Function(f) => format!("func {}", f.name),
        WorldItem::Type { id, .. } => {
            format!("type {}", r.types[*id].name.clone().unwrap_or_default())
        }
    }
}

/// Rule 2: every problem that makes `live` not a compatible superset of
/// `frozen` (empty when it is one).
fn compat_problems(frozen_dir: &Path, live_dir: &Path) -> Vec<String> {
    let (fr, fp) = load(frozen_dir);
    let (lr, lp) = load(live_dir);
    let mut problems = Vec::new();
    let (fname, lname) = (&fr.packages[fp].name, &lr.packages[lp].name);
    if (&fname.namespace, &fname.name) != (&lname.namespace, &lname.name) {
        problems.push(format!(
            "package {}:{} became {}:{}",
            fname.namespace, fname.name, lname.namespace, lname.name
        ));
        return problems;
    }
    match (&fname.version, &lname.version) {
        (Some(f), Some(l)) => {
            if f.major != l.major {
                problems.push(format!(
                    "major version {f} -> {l}: a new major version is a new world, not a change"
                ));
            } else if l < f {
                problems.push(format!("version went down: {f} -> {l}"));
            }
        }
        (f, l) => {
            if f != l {
                problems.push(format!("version {f:?} -> {l:?}"));
            }
        }
    }
    for (name, fid) in &fr.packages[fp].interfaces {
        let Some(lid) = lr.packages[lp].interfaces.get(name) else {
            problems.push(format!("interface {name} removed"));
            continue;
        };
        let f_items = interface_items(&fr, *fid);
        let l_items = interface_items(&lr, *lid);
        for (item, def) in &f_items {
            match l_items.get(item) {
                None => problems.push(format!("{name}: {item} removed")),
                Some(l) if l != def => {
                    problems.push(format!("{name}: {item} changed: {def} -> {l}"));
                }
                Some(_) => {}
            }
        }
    }
    for (name, fw) in &fr.packages[fp].worlds {
        let Some(lw) = lr.packages[lp].worlds.get(name) else {
            problems.push(format!("world {name} removed"));
            continue;
        };
        let (fw, lw) = (&fr.worlds[*fw], &lr.worlds[*lw]);
        for (dir, f_items, l_items) in [
            ("import", &fw.imports, &lw.imports),
            ("export", &fw.exports, &lw.exports),
        ] {
            let have: Vec<String> = l_items
                .iter()
                .map(|(k, i)| world_item_name(&lr, k, i))
                .collect();
            for (k, i) in f_items {
                let n = world_item_name(&fr, k, i);
                if !have.contains(&n) {
                    problems.push(format!("world {name}: {dir} {n} removed"));
                }
            }
        }
    }
    problems
}

#[test]
fn frozen_versions_are_unchanged_and_the_live_package_is_a_superset() {
    let frozen_root = api_dir().join("wit-frozen");
    assert!(
        frozen_root.join("README.md").is_file(),
        "wit-frozen/README.md documents the mechanism"
    );
    let live = api_dir().join("wit");
    let (lr, lp) = load(&live);
    let live_version = lr.packages[lp].name.version.clone().expect("versioned");
    let mut versions = Vec::new();
    for e in std::fs::read_dir(&frozen_root).unwrap() {
        let p = e.unwrap().path();
        if !p.is_dir() {
            continue;
        }
        let v = p.file_name().unwrap().to_string_lossy().into_owned();
        check_frozen_digests(&v, &p, FROZEN).unwrap_or_else(|e| panic!("{e}"));
        let fv = semver::Version::parse(&v).unwrap_or_else(|e| panic!("wit-frozen/{v}: {e}"));
        if fv.major == live_version.major {
            let problems = compat_problems(&p, &live);
            assert!(
                problems.is_empty(),
                "the live WIT is not a compatible superset of {v}:\n{}",
                problems.join("\n")
            );
        }
        versions.push(v);
    }
    // Every recorded version has its directory.
    for (v, _, _) in FROZEN {
        assert!(
            versions.iter().any(|x| x == v),
            "FROZEN names {v}, which is missing"
        );
    }
    println!("frozen versions: {versions:?}; live {live_version}");
}

#[test]
fn the_live_package_is_compatible_with_itself() {
    let live = api_dir().join("wit");
    assert_eq!(compat_problems(&live, &live), Vec::<String>::new());
}

#[test]
fn the_checker_accepts_additions_and_refuses_changes() {
    let root = api_dir().join("tests/wit-compat");
    let base = root.join("base");
    let mut seen = 0;
    for e in std::fs::read_dir(&root).unwrap() {
        let p = e.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if name == "base" {
            continue;
        }
        let problems = compat_problems(&base, &p);
        if name.starts_with("ok-") {
            assert!(problems.is_empty(), "{name}: {problems:?}");
        } else {
            assert!(name.starts_with("bad-"), "{name}");
            assert!(!problems.is_empty(), "{name} was accepted");
            println!("{name}: {}", problems.join("; "));
        }
        seen += 1;
    }
    assert!(seen >= 20, "{seen} fixtures");
}

#[test]
fn a_changed_frozen_file_is_detected() {
    let base = api_dir().join("tests/wit-compat/base");
    let bytes = std::fs::read(base.join("api.wit")).unwrap();
    let digest = sha256_hex(&bytes);
    let recorded = [("1.0.0", "api.wit", digest.as_str())];
    assert_eq!(check_frozen_digests("1.0.0", &base, &recorded), Ok(()));
    // One byte changed, a file added, a version without digests.
    let tmp = std::env::temp_dir().join(format!("wit-frozen-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let mut changed = bytes.clone();
    *changed.last_mut().unwrap() ^= 1;
    std::fs::write(tmp.join("api.wit"), &changed).unwrap();
    assert!(check_frozen_digests("1.0.0", &tmp, &recorded).is_err());
    std::fs::write(tmp.join("api.wit"), &bytes).unwrap();
    assert_eq!(check_frozen_digests("1.0.0", &tmp, &recorded), Ok(()));
    std::fs::write(tmp.join("extra.wit"), b"").unwrap();
    assert!(check_frozen_digests("1.0.0", &tmp, &recorded).is_err());
    assert!(check_frozen_digests("1.1.0", &base, &recorded).is_err());
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Prints the `FROZEN` lines for a directory of `wit-frozen/` (README,
/// step 3): `cargo test -p hermitty-plugin-api --test wit_stability --
/// --nocapture print_digests`.
#[test]
fn print_digests() {
    for e in std::fs::read_dir(api_dir().join("wit-frozen")).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            let v = p.file_name().unwrap().to_string_lossy().into_owned();
            for (name, bytes) in wit_files(&p) {
                println!("    (\"{v}\", \"{name}\", \"{}\"),", sha256_hex(&bytes));
            }
        }
    }
}

/// The Go SDK keeps a copy of the WIT (a Go module cannot reach outside its
/// directory). It must equal the source: run `sdk/go/generate.sh` after a
/// WIT change, which also regenerates the Go bindings.
#[test]
fn the_go_sdk_copy_of_the_wit_is_current() {
    let live = wit_files(&api_dir().join("wit"));
    let go = wit_files(&api_dir().join("../../sdk/go/wit"));
    let names = |v: &[(String, Vec<u8>)]| v.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    assert_eq!(
        names(&go),
        names(&live),
        "sdk/go/wit is out of date: run sdk/go/generate.sh"
    );
    for ((n, a), (_, b)) in live.iter().zip(&go) {
        assert!(
            a == b,
            "sdk/go/wit/{n} differs from crates/plugin-api/wit/{n}: run sdk/go/generate.sh"
        );
    }
}
