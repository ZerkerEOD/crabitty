//! `info ID [--json]` (spec 9.6): manifest, trust, install record,
//! capabilities with their grant mode and state.

use std::process::ExitCode;

use super::list::items;
use super::{Args, Ctx, Outcome, plain, plugin_id, print_json, when};

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(args, &[], &["json"])?;
    let id = plugin_id(a.pos.first(), "info ID [--json]")?;
    let ctx = Ctx::new()?;
    let inst = ctx.installer()?;
    let item = items(&ctx, &inst)?
        .into_iter()
        .find(|i| i.id == id)
        .ok_or_else(|| format!("{id} is not installed"))?;
    let grants = inst.load_grants().map_err(|e| e.to_string())?;
    let granted = grants.of(&id);
    let caps: Vec<serde_json::Value> = item
        .manifest
        .iter()
        .flat_map(|m| m.capabilities.iter().map(move |c| (m, c)))
        .map(|(m, c)| {
            serde_json::json!({
                "capability": c.to_string(),
                "risk": format!("{:?}", c.risk()).to_lowercase(),
                "mode": super::grants::mode_name(c.grant(item.trust, m.kind)),
                "granted": granted.contains(c),
            })
        })
        .collect();
    if a.flag("json") {
        let mut v = item.json();
        if let Some(m) = &item.manifest {
            v["description"] = m.description.clone().into();
            v["publisher"] = m.publisher.clone().into();
            v["license"] = m.license.clone().into();
            v["homepage"] = m.homepage.clone().into();
            v["api"] = m.api.to_string().into();
            v["actions"] = m
                .actions
                .iter()
                .map(|x| id.action(&x.name))
                .collect::<Vec<_>>()
                .into();
        }
        if let Some(r) = &item.record {
            v["highest"] = r.highest.to_string().into();
            v["key"] = r.key.clone().into();
            v["archive_sha256"] = r.archive_sha256.clone().into();
            v["entry_sha256"] = r.entry_sha256.clone().into();
            v["installed_at"] = r.installed_at.into();
        }
        v["capabilities"] = caps.into();
        print_json(&v);
        return Ok(ExitCode::SUCCESS);
    }
    println!("{id} {}", plain(&item.version));
    if let Some(m) = &item.manifest {
        println!("  name:        {}", plain(&m.name));
        if !m.description.is_empty() {
            println!("  description: {}", plain(&m.description));
        }
        if !m.publisher.is_empty() {
            println!(
                "  publisher:   {} (as the package says)",
                plain(&m.publisher)
            );
        }
        println!("  kind:        {:?}, api {}", m.kind, m.api);
    }
    println!(
        "  trust:       {}{}",
        item.trust.label(),
        if item.revoked {
            " (signing key revoked)"
        } else {
            ""
        }
    );
    println!("  origin:      {} ({})", item.origin, item.path);
    println!(
        "  state:       {}",
        if item.enabled { "enabled" } else { "disabled" }
    );
    if let Some(r) = &item.record {
        if let Some(k) = &r.key {
            println!("  key:         {k}");
        }
        println!("  archive:     sha256 {}", r.archive_sha256);
        println!("  installed:   {}", when(r.installed_at));
    }
    for c in &caps {
        println!(
            "  {:<40} {:<7} {:<11} {}",
            c["capability"].as_str().unwrap_or(""),
            c["risk"].as_str().unwrap_or(""),
            c["mode"].as_str().unwrap_or(""),
            if c["granted"].as_bool() == Some(true) {
                "granted"
            } else {
                ""
            }
        );
    }
    Ok(ExitCode::SUCCESS)
}
