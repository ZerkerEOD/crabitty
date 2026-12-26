//! The API reference in `docs/plugins/api/` is generated from the WIT
//! files' doc comments (plugins spec 11.3: one page per interface; the WIT
//! is the source). This test fails when the pages are out of date;
//! regenerate them with
//! `UPDATE_API_DOCS=1 cargo test -p <this crate> --test api_docs`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use wit_parser::{Docs, Function, Resolve, Type, TypeDefKind, WorldItem};

fn docs_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/plugins/api")
}

fn doc(d: &Docs) -> String {
    d.contents.clone().unwrap_or_default().trim().to_owned()
}

/// A type as written in WIT.
fn ty(r: &Resolve, t: &Type) -> String {
    match t {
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
            if let Some(n) = &td.name {
                return n.clone();
            }
            let o = |t: &Option<Type>| t.as_ref().map_or("_".to_owned(), |t| ty(r, t));
            match &td.kind {
                TypeDefKind::List(t) => format!("list<{}>", ty(r, t)),
                TypeDefKind::Option(t) => format!("option<{}>", ty(r, t)),
                TypeDefKind::Result(x) => match (&x.ok, &x.err) {
                    (None, None) => "result".into(),
                    _ => format!("result<{}, {}>", o(&x.ok), o(&x.err)),
                },
                TypeDefKind::Tuple(x) => format!(
                    "tuple<{}>",
                    x.types
                        .iter()
                        .map(|t| ty(r, t))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                TypeDefKind::Type(t) => ty(r, t),
                other => format!("{other:?}"),
            }
        }
    }
}

fn signature(r: &Resolve, f: &Function) -> String {
    let params = f
        .params
        .iter()
        .map(|p| format!("{}: {}", p.name, ty(r, &p.ty)))
        .collect::<Vec<_>>()
        .join(", ");
    match &f.result {
        Some(t) => format!("{}: func({params}) -> {}", f.name, ty(r, t)),
        None => format!("{}: func({params})", f.name),
    }
}

/// Indents a doc comment as `///` lines.
fn wit_doc(out: &mut String, d: &str, indent: &str) {
    for l in d.lines() {
        let _ = writeln!(out, "{indent}/// {l}").map(|()| ());
    }
}

/// Where each interface lives in the SDKs.
fn sdk_names(iface: &str) -> (&'static str, &'static str) {
    match iface {
        "types" => ("`crabitty_plugin_sdk::Error`, `types`", "`host/types`"),
        "log" => ("`crabitty_plugin_sdk::log`", "`host/log`"),
        "terminal" => ("`crabitty_plugin_sdk::terminal`", "`host/terminal`"),
        "profiles" => ("`crabitty_plugin_sdk::profiles`", "`host/profiles`"),
        "events" => ("`crabitty_plugin_sdk::events`", "`host/events`"),
        "ui" => ("`crabitty_plugin_sdk::ui`", "`host/ui`"),
        "palette" => ("`crabitty_plugin_sdk::palette`", "`host/palette`"),
        "storage" => ("`crabitty_plugin_sdk::storage`", "`host/storage`"),
        "files" => ("`crabitty_plugin_sdk::files`", "`host/files`"),
        "secrets" => ("`crabitty_plugin_sdk::secrets`", "`host/secrets`"),
        "net" => ("`crabitty_plugin_sdk::net`", "`host/net`"),
        "clipboard" => ("`crabitty_plugin_sdk::clipboard`", "`host/clipboard`"),
        "timers" => ("`crabitty_plugin_sdk::timers`", "`host/timers`"),
        "settings" => ("`crabitty_plugin_sdk::settings`", "`host/settings`"),
        "guest" => (
            "the `Plugin` trait and `export!`",
            "`plugin.Register(plugin.Handlers{...})`",
        ),
        "fs" | "process" => (
            "service plugins only (no Rust service SDK yet)",
            "`service` package: `Conn.FS`, `Conn.Process`",
        ),
        "ui2" => (
            "`crabitty_plugin_sdk::ui::set_status_icon`, `ui::StatusIcon`",
            "service plugins: `service` package `Conn.SetStatusIcon` (components: not yet)",
        ),
        "ui3" => (
            "`crabitty_plugin_sdk::ui::set_status_icon3`, `ui::StatusIcon3`",
            "service plugins: `service` package `Conn.SetStatusIcon3` (components: not yet)",
        ),
        "own-program" => (
            "service plugins only: `crabitty_plugin_rpc::own`, `PluginConn::open_own_program`",
            "`service` package: `Conn.OpenOwnProgram`",
        ),
        "git" => (
            "service plugins only: `crabitty_plugin_rpc::own`, `PluginConn::pane_state`",
            "`service` package: `Conn.PaneState`",
        ),
        "fs2" | "processes" => (
            "service plugins only: `crabitty_plugin_rpc::procs`",
            "`service` package: `Conn.Call` with the WIT name (no typed call yet)",
        ),
        _ => ("-", "-"),
    }
}

fn page(r: &Resolve, ns: &str, name: &str, id: wit_parser::InterfaceId, version: &str) -> String {
    let i = &r.interfaces[id];
    let mut out = String::new();
    let (rust, go) = sdk_names(name);
    let _ = writeln!(out, "# `{name}`\n");
    let _ = writeln!(
        out,
        "<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->\n"
    );
    let _ = writeln!(out, "WIT interface `{ns}:plugin/{name}@{version}`.\n");
    let _ = writeln!(out, "{}\n", doc(&i.docs));
    let _ = writeln!(
        out,
        "| SDK | Where |\n|---|---|\n| Rust | {rust} |\n| Go | {go} |\n"
    );
    if !i.types.is_empty() {
        let _ = writeln!(out, "## Types\n");
    }
    for (tname, tid) in &i.types {
        let td = &r.types[*tid];
        let mut w = String::new();
        wit_doc(&mut w, &doc(&td.docs), "");
        match &td.kind {
            TypeDefKind::Record(x) => {
                let _ = writeln!(w, "record {tname} {{");
                for f in &x.fields {
                    wit_doc(&mut w, &doc(&f.docs), "    ");
                    let _ = writeln!(w, "    {}: {},", f.name, ty(r, &f.ty));
                }
                w.push_str("}\n");
            }
            TypeDefKind::Variant(x) => {
                let _ = writeln!(w, "variant {tname} {{");
                for c in &x.cases {
                    wit_doc(&mut w, &doc(&c.docs), "    ");
                    match &c.ty {
                        Some(t) => {
                            let _ = writeln!(w, "    {}({}),", c.name, ty(r, t));
                        }
                        None => {
                            let _ = writeln!(w, "    {},", c.name);
                        }
                    }
                }
                w.push_str("}\n");
            }
            TypeDefKind::Enum(x) => {
                let _ = writeln!(w, "enum {tname} {{");
                for c in &x.cases {
                    wit_doc(&mut w, &doc(&c.docs), "    ");
                    let _ = writeln!(w, "    {},", c.name);
                }
                w.push_str("}\n");
            }
            TypeDefKind::Flags(x) => {
                let _ = writeln!(w, "flags {tname} {{");
                for c in &x.flags {
                    wit_doc(&mut w, &doc(&c.docs), "    ");
                    let _ = writeln!(w, "    {},", c.name);
                }
                w.push_str("}\n");
            }
            TypeDefKind::Type(t) => {
                // A `use` of another interface's type, or an alias.
                let target = match t {
                    Type::Id(other) => match r.types[*other].owner {
                        wit_parser::TypeOwner::Interface(o) if o != id => format!(
                            "use {}.{{{}}}",
                            r.interfaces[o].name.clone().unwrap_or_default(),
                            r.types[*other].name.clone().unwrap_or_default()
                        ),
                        _ => format!("type {tname} = {}", ty(r, t)),
                    },
                    _ => format!("type {tname} = {}", ty(r, t)),
                };
                let _ = writeln!(w, "{target};");
            }
            other => {
                let _ = writeln!(w, "type {tname} = {other:?};");
            }
        }
        let _ = writeln!(out, "### `{tname}`\n\n```wit\n{w}```\n");
    }
    if !i.functions.is_empty() {
        let _ = writeln!(out, "## Functions\n");
    }
    for (fname, f) in &i.functions {
        let _ = writeln!(
            out,
            "### `{fname}`\n\n```wit\n{};\n```\n\n{}\n",
            signature(r, f),
            doc(&f.docs)
        );
    }
    out
}

fn generate() -> Vec<(String, String)> {
    let mut r = Resolve::default();
    let (pkg, _) = r
        .push_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("wit"))
        .unwrap();
    let version = r.packages[pkg]
        .name
        .version
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    let ns = r.packages[pkg].name.namespace.clone();
    let mut pages = Vec::new();
    let mut index = String::from(
        "# API reference\n\n<!-- Generated from crates/plugin-api/wit by crates/plugin-api/tests/api_docs.rs; do not edit. -->\n\n",
    );
    let _ = writeln!(
        index,
        "The plugin API is the WIT package `{ns}:plugin@{version}`. One page per interface; every\n\
         function names the capability it needs in a `Capability:` line (\"none\": every plugin may call\n\
         it). A call without its capability returns `error::denied`. Version `{version}` is a\n\
         pre-release: nothing is promised until 1.0.0 is frozen.\n"
    );
    for (wname, wid) in &r.packages[pkg].worlds {
        let w = &r.worlds[*wid];
        let _ = writeln!(index, "## World `{wname}`\n\n{}\n", doc(&w.docs));
        let list = |items: &wit_parser::IndexMap<wit_parser::WorldKey, WorldItem>| {
            items
                .values()
                .filter_map(|i| match i {
                    WorldItem::Interface { id, .. } => r.interfaces[*id].name.clone(),
                    _ => None,
                })
                .map(|n| format!("[`{n}`]({n}.md)"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let _ = writeln!(
            index,
            "- Imports (the host provides): {}\n- Exports (the plugin provides): {}\n",
            list(&w.imports),
            list(&w.exports)
        );
    }
    let _ = writeln!(index, "## Interfaces\n\n| Interface | Summary |\n|---|---|");
    for (name, id) in &r.packages[pkg].interfaces {
        let first = doc(&r.interfaces[*id].docs)
            .split(". ")
            .next()
            .unwrap_or_default()
            .replace('\n', " ")
            .trim_end_matches('.')
            .to_owned();
        let _ = writeln!(index, "| [`{name}`]({name}.md) | {first}. |");
        pages.push((format!("{name}.md"), page(&r, &ns, name, *id, &version)));
    }
    pages.push(("README.md".into(), index));
    pages
}

#[test]
fn api_reference_is_current() {
    let dir = docs_dir();
    let pages = generate();
    if std::env::var_os("UPDATE_API_DOCS").is_some() {
        std::fs::create_dir_all(&dir).unwrap();
        for (name, text) in &pages {
            std::fs::write(dir.join(name), text).unwrap();
        }
        println!("wrote {} pages to {}", pages.len(), dir.display());
        return;
    }
    let mut stale = Vec::new();
    for (name, text) in &pages {
        match std::fs::read_to_string(dir.join(name)) {
            Ok(have) if have == *text => {}
            _ => stale.push(name.clone()),
        }
    }
    assert!(
        stale.is_empty(),
        "docs/plugins/api is out of date ({stale:?}): run \
         UPDATE_API_DOCS=1 cargo test --test api_docs (in crates/plugin-api)"
    );
}
