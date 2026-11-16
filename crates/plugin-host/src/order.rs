//! Load order (owner spec 5.6; plugins spec 4.4): a topological sort over
//! `depends` (required) and `load_after` (order only, when present), with
//! cycle detection and a clear error. Ties keep the input order (sorted by
//! id by the caller), so the order is stable.

use std::collections::{BTreeMap, BTreeSet};

use hermitty_plugin_api::Manifest;

/// Why a plugin cannot load.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OrderProblem {
    /// A required plugin is not installed or not enabled.
    Missing {
        /// The plugin.
        plugin: String,
        /// What it needs.
        needs: String,
    },
    /// A required plugin's version does not match the range.
    Version {
        /// The plugin.
        plugin: String,
        /// What it needs.
        needs: String,
        /// The range.
        range: String,
        /// Installed version.
        found: String,
    },
    /// Plugins in a cycle (ids in cycle order).
    Cycle(Vec<String>),
}

/// The load order of `plugins` (enabled ones) and the plugins that cannot
/// load, with why. Plugins that depend on one that cannot load cannot load
/// either.
pub fn load_order(plugins: &[&Manifest]) -> (Vec<String>, Vec<OrderProblem>) {
    let by_id: BTreeMap<&str, &Manifest> = plugins.iter().map(|m| (m.id.as_str(), *m)).collect();
    let mut problems = Vec::new();
    let mut bad: BTreeSet<&str> = BTreeSet::new();
    for m in plugins {
        for (dep, range) in &m.depends {
            match by_id.get(dep.as_str()) {
                None => {
                    problems.push(OrderProblem::Missing {
                        plugin: m.id.to_string(),
                        needs: dep.to_string(),
                    });
                    bad.insert(m.id.as_str());
                }
                Some(d) if !range.matches(&d.version) => {
                    problems.push(OrderProblem::Version {
                        plugin: m.id.to_string(),
                        needs: dep.to_string(),
                        range: range.to_string(),
                        found: d.version.to_string(),
                    });
                    bad.insert(m.id.as_str());
                }
                Some(_) => {}
            }
        }
    }
    // Edges: dependency -> dependant.
    let mut preds: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for m in plugins {
        let e = preds.entry(m.id.as_str()).or_default();
        for d in m.depends.keys().chain(m.load_after.iter()) {
            if by_id.contains_key(d.as_str()) {
                e.insert(d.as_str());
            }
        }
    }
    // Kahn's algorithm in input order.
    let mut order: Vec<&str> = Vec::new();
    let mut done: BTreeSet<&str> = BTreeSet::new();
    loop {
        let next = plugins
            .iter()
            .map(|m| m.id.as_str())
            .find(|id| !done.contains(id) && preds[id].iter().all(|p| done.contains(p)));
        let Some(id) = next else { break };
        done.insert(id);
        order.push(id);
    }
    if done.len() < plugins.len() {
        let mut stuck: Vec<String> = plugins
            .iter()
            .map(|m| m.id.as_str())
            .filter(|id| !done.contains(id))
            .map(str::to_owned)
            .collect();
        stuck.sort();
        for s in &stuck {
            if let Some(m) = by_id.get(s.as_str()) {
                bad.insert(m.id.as_str());
            }
        }
        problems.push(OrderProblem::Cycle(stuck));
    }
    // Propagate: anything depending (required) on a bad plugin is bad.
    loop {
        let before = bad.len();
        for m in plugins {
            if m.depends.keys().any(|d| bad.contains(d.as_str())) {
                bad.insert(m.id.as_str());
            }
        }
        if bad.len() == before {
            break;
        }
    }
    let order = order
        .into_iter()
        .filter(|id| !bad.contains(id))
        .map(str::to_owned)
        .collect();
    (order, problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(id: &str, version: &str, depends: &[(&str, &str)], after: &[&str]) -> Manifest {
        let deps: String = depends
            .iter()
            .map(|(d, r)| format!("\"{d}\" = \"{r}\"\n"))
            .collect();
        let after: Vec<String> = after.iter().map(|a| format!("\"{a}\"")).collect();
        let text = format!(
            "manifest = 1\nid = \"{id}\"\nname = \"x\"\nversion = \"{version}\"\napi = \"1.0\"\n\
             kind = \"component\"\nload_after = [{}]\n[entry]\ncomponent = \"x.wasm\"\n[depends]\n{deps}",
            after.join(",")
        );
        Manifest::parse(text.as_bytes()).unwrap()
    }

    #[test]
    fn orders_and_reports() {
        let a = m("dev.x.a", "1.0.0", &[("dev.x.b", "^1")], &[]);
        let b = m("dev.x.b", "1.2.0", &[], &["dev.x.c"]);
        let c = m("dev.x.c", "1.0.0", &[], &[]);
        let (order, problems) = load_order(&[&a, &b, &c]);
        assert_eq!(order, ["dev.x.c", "dev.x.b", "dev.x.a"]);
        assert!(problems.is_empty());

        let old = m("dev.x.b", "0.9.0", &[], &[]);
        let (order, problems) = load_order(&[&a, &old]);
        assert_eq!(order, ["dev.x.b"]);
        assert!(matches!(problems[0], OrderProblem::Version { .. }));

        let p = m("dev.x.p", "1.0.0", &[("dev.x.q", "^1")], &[]);
        let q = m("dev.x.q", "1.0.0", &[], &["dev.x.p"]);
        let r = m("dev.x.r", "1.0.0", &[("dev.x.q", "^1")], &[]);
        let (order, problems) = load_order(&[&p, &q, &r]);
        assert!(order.is_empty(), "{order:?}");
        assert_eq!(
            problems,
            [OrderProblem::Cycle(vec![
                "dev.x.p".into(),
                "dev.x.q".into(),
                "dev.x.r".into()
            ])]
        );

        let lonely = m("dev.x.l", "1.0.0", &[("dev.x.none", "^1")], &[]);
        let (order, problems) = load_order(&[&lonely, &c]);
        assert_eq!(order, ["dev.x.c"]);
        assert!(matches!(problems[0], OrderProblem::Missing { .. }));
    }
}
