//! `enable ID` and `disable ID` (spec 4.8, 9.6): edit `plugins.disabled`
//! in the user's config file through the lossless editor of the config
//! crate (comments and layout kept; the file is replaced atomically), so
//! running windows pick the change up through their config watcher.

use std::process::ExitCode;

use hermitty_config::edit::{
    Edit, EditError, Value, lookup, parse_table, read_config_file, write_user_file,
};

use super::{Args, Ctx, Outcome, plugin_id};

pub fn run(args: &[String], enable: bool) -> Outcome {
    let a = Args::parse(args, &[], &[])?;
    let word = if enable { "enable" } else { "disable" };
    let id = plugin_id(a.pos.first(), &format!("{word} ID"))?;
    let ctx = Ctx::new()?;
    let known = ctx.layout.bundled_dir(&id).is_some()
        || ctx
            .installer()
            .ok()
            .and_then(|i| {
                Some(
                    i.installed().ok()?.get(&id).is_some()
                        || i.dev_entries().ok()?.dev.iter().any(|d| d.id == id),
                )
            })
            .unwrap_or(false);
    if !known {
        eprintln!("note: {id} is not installed; the setting is recorded anyway");
    }
    // The file can change between reading and writing (another editor,
    // the settings screen): the editor refuses then, and we retry.
    for _ in 0..5 {
        let file = read_config_file(&ctx.config_file).map_err(|e| e.to_string())?;
        let table = if file.text.trim().is_empty() {
            Default::default()
        } else {
            parse_table(&file.text).ok_or("the config file is not valid TOML; fix it first")?
        };
        let current: Vec<String> = match lookup(&table, "plugins.disabled") {
            None => Vec::new(),
            Some(Value::Array(v)) => v
                .iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect(),
            Some(_) => return Err("plugins.disabled is not a list".into()),
        };
        let mut next = current.clone();
        if enable {
            next.retain(|x| x != id.as_str());
        } else if !next.iter().any(|x| x == id.as_str()) {
            next.push(id.to_string());
        }
        if next == current {
            println!("{id} is already {word}d");
            return Ok(ExitCode::SUCCESS);
        }
        let value = Value::Array(next.into_iter().map(Value::String).collect());
        match write_user_file(
            &ctx.config_file,
            file.stamp,
            &[Edit::set("plugins.disabled", value)],
        ) {
            Ok(_) => {
                println!("{word}d {id}");
                return Ok(ExitCode::SUCCESS);
            }
            Err(EditError::Changed) => continue,
            Err(e) => return Err(format!("{}: {e}", ctx.config_file.display())),
        }
    }
    Err("the config file keeps changing; try again".into())
}
