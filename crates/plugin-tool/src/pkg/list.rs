//! `list [--json]` (spec 9.6): installed, bundled and development plugins
//! with version, trust and whether they are enabled.

use std::process::ExitCode;

use crabitty_plugin_api::{Manifest, PluginId, TrustLevel};
use crabitty_plugin_package::installer::{FsInstaller, read_dev_manifest};

use super::{Args, Ctx, Outcome, plain, print_json};

/// One plugin as `list` and `info` show it.
pub(super) struct Item {
    pub id: PluginId,
    pub origin: &'static str,
    pub trust: TrustLevel,
    pub version: String,
    pub enabled: bool,
    pub revoked: bool,
    pub path: String,
    pub manifest: Option<Manifest>,
    pub record: Option<crabitty_plugin_package::rollback::InstallRecord>,
}

impl Item {
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id.to_string(),
            "name": self.manifest.as_ref().map(|m| m.name.clone()),
            "version": self.version,
            "origin": self.origin,
            "trust": self.trust,
            "enabled": self.enabled,
            "revoked": self.revoked,
            "kind": self.manifest.as_ref().map(|m| m.kind),
            "path": self.path,
        })
    }
}

/// Every plugin the host would know about, sorted by id.
pub(super) fn items(ctx: &Ctx, inst: &FsInstaller) -> Result<Vec<Item>, String> {
    let plugins = ctx.plugins();
    let enabled =
        |id: &PluginId| plugins.enabled && !plugins.disabled.iter().any(|d| d == id.as_str());
    let mut out = Vec::new();
    for r in inst.installed().map_err(|e| e.to_string())?.plugin {
        let m = inst.manifest_of(&r).ok();
        out.push(Item {
            enabled: enabled(&r.id) && (plugins.allow_untrusted || !r.trust.is_untrusted()),
            origin: "installed",
            trust: r.trust,
            version: r.version.to_string(),
            revoked: r.revoked,
            path: ctx
                .layout
                .version_dir(&r.id, &r.version)
                .to_string_lossy()
                .into_owned(),
            manifest: m,
            id: r.id.clone(),
            record: Some(r),
        });
    }
    if let Some(b) = &ctx.layout.bundled
        && let Ok(rd) = std::fs::read_dir(b)
    {
        for e in rd.flatten() {
            let Ok(id) = PluginId::parse(&e.file_name().to_string_lossy()) else {
                continue;
            };
            let Ok(m) = read_dev_manifest(&e.path()) else {
                continue;
            };
            out.push(Item {
                enabled: enabled(&id),
                origin: "bundled",
                trust: TrustLevel::Bundled,
                version: m.version.to_string(),
                revoked: false,
                path: e.path().to_string_lossy().into_owned(),
                manifest: Some(m),
                id,
                record: None,
            });
        }
    }
    for d in inst.dev_entries().map_err(|e| e.to_string())?.dev {
        let m = read_dev_manifest(std::path::Path::new(&d.path)).ok();
        out.push(Item {
            enabled: enabled(&d.id) && plugins.developer_mode && plugins.allow_untrusted,
            origin: "dev",
            trust: TrustLevel::Unsigned,
            version: m.as_ref().map_or("?".into(), |m| m.version.to_string()),
            revoked: false,
            path: d.path,
            manifest: m,
            id: d.id,
            record: None,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

pub fn run(args: &[String]) -> Outcome {
    let a = Args::parse(args, &[], &["json"])?;
    let ctx = Ctx::new()?;
    let inst = ctx.installer()?;
    let items = items(&ctx, &inst)?;
    if a.flag("json") {
        print_json(&serde_json::Value::Array(
            items.iter().map(Item::json).collect(),
        ));
        return Ok(ExitCode::SUCCESS);
    }
    if items.is_empty() {
        println!("no plugins installed");
    }
    for i in &items {
        let mut flags = String::new();
        if i.revoked {
            flags.push_str(" [key revoked]");
        }
        if i.origin == "dev" {
            flags.push_str(" [dev]");
        }
        println!(
            "{:<40} {:<14} {:<22} {}{}{}",
            i.id.to_string(),
            plain(&i.version),
            i.trust.label(),
            if i.enabled { "enabled" } else { "disabled" },
            flags,
            i.manifest
                .as_ref()
                .map(|m| format!("  {}", plain(&m.name)))
                .unwrap_or_default()
        );
    }
    Ok(ExitCode::SUCCESS)
}
