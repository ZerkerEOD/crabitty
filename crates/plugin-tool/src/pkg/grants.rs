//! `grants ID [--revoke CAP] [--grant CAP] [--json]` (spec 7.2): shows
//! each capability the plugin declares with how and when it was granted,
//! its mode at the plugin's trust level and its first use; `--revoke` and
//! `--grant` change one grant (the trust table still decides: a "never"
//! cell is refused). A running host notices through the generation file.

use std::process::ExitCode;

use hermitty_plugin_api::{Capability, GrantMode};

use super::{Args, Ctx, Outcome, plugin_id, print_json, when};

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(args, &["revoke", "grant"], &["json"])?;
    let id = plugin_id(
        a.pos.first(),
        "grants ID [--revoke CAP] [--grant CAP] [--json]",
    )?;
    let ctx = Ctx::new()?;
    let mut inst = ctx.installer()?;
    for c in a.values("revoke") {
        let cap = Capability::parse(c).map_err(|e| e.to_string())?;
        if inst.revoke(&id, &cap).map_err(|e| e.to_string())? {
            println!("revoked {cap}");
        } else {
            println!("{cap} was not granted");
        }
    }
    for c in a.values("grant") {
        let cap = Capability::parse(c).map_err(|e| e.to_string())?;
        inst.grant(&id, cap.clone()).map_err(|e| e.to_string())?;
        println!("granted {cap}");
    }
    let (trust, manifest) = if let Some(r) = inst.installed().map_err(|e| e.to_string())?.get(&id) {
        (r.trust, inst.manifest_of(r).map_err(|e| e.to_string())?)
    } else if let Some(d) = inst
        .dev_entries()
        .map_err(|e| e.to_string())?
        .dev
        .into_iter()
        .find(|d| d.id == id)
    {
        (
            hermitty_plugin_api::TrustLevel::Unsigned,
            hermitty_plugin_package::installer::read_dev_manifest(std::path::Path::new(&d.path))
                .map_err(|e| e.to_string())?,
        )
    } else {
        return Err(format!("{id} is not installed"));
    };
    let g = inst.load_grants().map_err(|e| e.to_string())?;
    let list = g.plugin.get(&id).cloned().unwrap_or_default();
    let used = g.used.get(&id).cloned().unwrap_or_default();
    let rows: Vec<serde_json::Value> = manifest
        .capabilities
        .iter()
        .map(|c| {
            let grant = list.iter().find(|x| &x.capability == c);
            let mode = c.grant(trust, manifest.kind);
            serde_json::json!({
                "capability": c.to_string(),
                "risk": format!("{:?}", c.risk()).to_lowercase(),
                "mode": mode_name(mode),
                "granted": grant.is_some(),
                "how": grant.map(|x| format!("{:?}", x.how).to_lowercase()),
                "granted_at": grant.map(|x| x.at),
                "first_used_at": used.get(c.name()),
            })
        })
        .collect();
    if a.flag("json") {
        print_json(&serde_json::json!({
            "id": id.to_string(),
            "trust": trust,
            "capabilities": rows,
        }));
        return Ok(ExitCode::SUCCESS);
    }
    println!("{id} ({})", trust.label());
    if rows.is_empty() {
        println!("  declares no capabilities");
    }
    for (c, r) in manifest.capabilities.iter().zip(&rows) {
        let state = match list.iter().find(|x| &x.capability == c) {
            Some(x) => format!(
                "granted ({}, {})",
                format!("{:?}", x.how).to_lowercase(),
                when(x.at)
            ),
            None => match c.grant(trust, manifest.kind) {
                GrantMode::FirstUse => "asked when used".into(),
                GrantMode::Never => "never at this trust level".into(),
                _ => "not granted".into(),
            },
        };
        let first = r["first_used_at"]
            .as_u64()
            .map(|t| format!(", first used {}", when(t)))
            .unwrap_or_default();
        println!("  {:<40} {state}{first}", c.to_string());
    }
    Ok(ExitCode::SUCCESS)
}

pub(super) fn mode_name(m: GrantMode) -> &'static str {
    match m {
        GrantMode::Declared => "declared",
        GrantMode::Install => "install",
        GrantMode::Individual => "individual",
        GrantMode::FirstUse => "first_use",
        GrantMode::Never => "never",
    }
}
