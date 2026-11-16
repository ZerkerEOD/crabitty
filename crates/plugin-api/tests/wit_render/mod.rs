//! Canonical texts of WIT types and functions, shared by the API stability
//! check (`wit_stability.rs`) and the component compatibility check
//! (`component_compat.rs`): two definitions compare equal exactly when they
//! are the same type.

#![allow(dead_code)]

use std::collections::BTreeMap;

use wit_parser::{Function, InterfaceId, Resolve, Type, TypeDefKind};

/// A canonical text of a type: named types by name and full definition.
pub fn render(r: &Resolve, ty: &Type) -> String {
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

/// A function's signature with canonical parameter and result types.
pub fn render_fn(r: &Resolve, f: &Function) -> String {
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
pub fn interface_items(r: &Resolve, id: InterfaceId) -> BTreeMap<String, String> {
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
