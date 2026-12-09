//! Kernel module management model (kmod/libkmod-inspired):
//! `modules.dep`, `modules.alias`, `modules.softdep`,
//! `modules.symbols*` parsing; dependency-ordered module loading;
//! modalias → module resolution.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};

/// One parsed `modules.dep` entry.
#[derive(Debug, Clone)]
pub struct DepEntry {
    /// Module path relative to /lib/modules/<kver>/ (e.g. "kernel/drivers/x.ko").
    pub path: String,
    /// Dependent module paths (continuation-line joined).
    pub deps: Vec<String>,
}

/// Parse `modules.dep`: `path.ko: dep1.ko dep2.ko` with `\`-continuations.
pub fn parse_modules_dep(text: &str) -> Vec<DepEntry> {
    // join continuation lines first
    let mut logical = String::new();
    for raw in text.lines() {
        let line = raw.trim_end();
        if let Some(stripped) = line.strip_suffix('\\') {
            logical.push_str(stripped);
            logical.push(' ');
        } else {
            logical.push_str(line);
            logical.push('\n');
        }
    }
    let mut out = Vec::new();
    for line in logical.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(colon) = line.find(':') else {
            continue;
        };
        let path = line[..colon].trim().to_string();
        let deps = line[colon + 1..]
            .split_whitespace()
            .map(str::to_string)
            .collect();
        out.push(DepEntry { path, deps });
    }
    out
}

/// Parse `modules.alias`: `alias module` per line.
pub fn parse_modules_alias(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.is_empty() || l.starts_with('#') {
                return None;
            }
            let mut it = l.split_whitespace();
            Some((it.next()?.to_string(), it.next()?.to_string()))
        })
        .collect()
}

/// Parse `modules.softdep`: `module pre: a b post: c d`.
#[derive(Debug, Clone, Default)]
pub struct Softdep {
    pub pre: Vec<String>,
    pub post: Vec<String>,
}

pub fn parse_modules_softdep(text: &str) -> BTreeMap<String, Softdep> {
    let mut map = BTreeMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut it = line.split_whitespace();
        let Some(name) = it.next() else { continue };
        let mut sd = Softdep::default();
        let mut mode: Option<&str> = None;
        for tok in it {
            match tok {
                "pre:" => mode = Some("pre"),
                "post:" => mode = Some("post"),
                _ => match mode {
                    Some("pre") => sd.pre.push(tok.to_string()),
                    Some("post") => sd.post.push(tok.to_string()),
                    _ => {}
                },
            }
        }
        map.insert(name.to_string(), sd);
    }
    map
}

/// Build the module dependency graph from modules.dep entries.
/// Returns map: module -> direct deps (both directions derivable).
pub fn dep_graph(entries: &[DepEntry]) -> BTreeMap<String, Vec<String>> {
    entries
        .iter()
        .map(|e| (e.path.clone(), e.deps.clone()))
        .collect()
}

/// Reverse deps: module -> modules that depend on it.
pub fn rdeps<'a>(graph: &'a BTreeMap<String, Vec<String>>, module: &str) -> Vec<&'a str> {
    graph
        .iter()
        .filter(|(_, deps)| deps.iter().any(|d| d == module))
        .map(|(m, _)| m.as_str())
        .collect()
}

/// Topological load order: dependencies before dependents.
/// Returns Err on cycle with the cycle members.
pub fn load_order(graph: &BTreeMap<String, Vec<String>>) -> Result<Vec<String>, Vec<String>> {
    let mut order = Vec::new();
    let mut state: BTreeMap<&str, u8> = BTreeMap::new(); // 0=unseen 1=in-stack 2=done
    let mut stack: Vec<String> = Vec::new();

    fn visit<'a>(
        node: &'a str,
        graph: &'a BTreeMap<String, Vec<String>>,
        state: &mut BTreeMap<&'a str, u8>,
        stack: &mut Vec<String>,
        order: &mut Vec<String>,
    ) -> Result<(), Vec<String>> {
        match state.get(node).copied().unwrap_or(0) {
            2 => return Ok(()),
            1 => {
                let pos = stack.iter().position(|s| s == node).unwrap_or(0);
                return Err(stack[pos..].to_vec());
            }
            _ => {}
        }
        state.insert(node, 1);
        stack.push(node.to_string());
        if let Some(deps) = graph.get(node) {
            for d in deps {
                visit(d, graph, state, stack, order)?;
            }
        }
        stack.pop();
        state.insert(node, 2);
        order.push(node.to_string());
        Ok(())
    }

    for node in graph.keys() {
        visit(node, graph, &mut state, &mut stack, &mut order)?;
    }
    Ok(order)
}

/// Apply softdep constraints: pre modules load before, post after.
/// Returns ordering violations as (softdep-module, constraint-kind, other).
pub fn softdep_violations(
    order: &[String],
    softdeps: &BTreeMap<String, Softdep>,
) -> Vec<(String, &'static str, String)> {
    let pos: BTreeMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(i, m)| (m.as_str(), i))
        .collect();
    let mut out = Vec::new();
    for (module, sd) in softdeps {
        let Some(&mp) = pos.get(module.as_str()) else {
            continue;
        };
        for pre in &sd.pre {
            if let Some(&pp) = pos.get(pre.as_str()) {
                if pp > mp {
                    out.push((module.clone(), "pre", pre.clone()));
                }
            }
        }
        for post in &sd.post {
            if let Some(&pp) = pos.get(post.as_str()) {
                if pp < mp {
                    out.push((module.clone(), "post", post.clone()));
                }
            }
        }
    }
    out
}

/// Resolve device modalias to module list using modules.alias.
/// Kernel modalias: trailing `*` or `-` acts as wildcard.
pub fn modalias_match(pattern: &str, alias: &str) -> bool {
    if pattern == alias {
        return true;
    }
    if let Some(p) = pattern.strip_suffix('*') {
        return alias.starts_with(p);
    }
    if let Some(p) = pattern.strip_suffix('-') {
        return alias.starts_with(p);
    }
    if pattern.contains('*') {
        return glob_match(pattern, alias);
    }
    false
}

fn glob_match(pat: &str, s: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = s.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = pi;
            star_t = ti;
            pi += 1;
        } else if star_p != usize::MAX {
            pi = star_p + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Find modules matching a device modalias.
pub fn modules_for_alias<'a>(
    alias_map: &'a [(String, String)],
    device_alias: &str,
) -> Vec<&'a str> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (pat, module) in alias_map {
        if modalias_match(pat, device_alias) && seen.insert(module.as_str()) {
            out.push(module.as_str());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEP: &str = "\
kernel/drivers/net/e1000e/e1000e.ko: kernel/lib/libcrc32c.ko
kernel/drivers/net/e1000/e1000.ko: kernel/lib/libcrc32c.ko
kernel/drivers/usb/host/xhci-hcd.ko: \\
\tkernel/drivers/usb/core/usbcore.ko
sound/core/snd.ko:
";

    #[test]
    fn dep_parse_continuation() {
        let entries = parse_modules_dep(DEP);
        assert_eq!(entries.len(), 4);
        let xhci = entries.iter().find(|e| e.path.contains("xhci")).unwrap();
        assert_eq!(
            xhci.deps,
            vec!["kernel/drivers/usb/core/usbcore.ko".to_string()]
        );
        let e1000e = entries.iter().find(|e| e.path.contains("e1000e")).unwrap();
        assert_eq!(e1000e.deps.len(), 1);
    }

    #[test]
    fn alias_and_softdep() {
        let aliases = parse_modules_alias("pci:v00008086d* e1000e\nusb:v*p* usbhid\n");
        assert_eq!(aliases.len(), 2);
        let sd = parse_modules_softdep("foo pre: bar baz post: qux\n");
        assert_eq!(sd["foo"].pre, vec!["bar".to_string(), "baz".to_string()]);
        assert_eq!(sd["foo"].post, vec!["qux".to_string()]);
    }

    #[test]
    fn load_order_topo() {
        let graph: BTreeMap<String, Vec<String>> = [
            ("a.ko".to_string(), vec!["b.ko".to_string()]),
            ("b.ko".to_string(), vec!["c.ko".to_string()]),
            ("c.ko".to_string(), vec![]),
            ("d.ko".to_string(), vec!["a.ko".to_string()]),
        ]
        .into_iter()
        .collect();
        let order = load_order(&graph).unwrap();
        let pos = |m: &str| order.iter().position(|x| x == m).unwrap();
        assert!(pos("c.ko") < pos("b.ko"));
        assert!(pos("b.ko") < pos("a.ko"));
        assert!(pos("a.ko") < pos("d.ko"));
        // cycle detection
        let cyc: BTreeMap<String, Vec<String>> = [
            ("x".to_string(), vec!["y".to_string()]),
            ("y".to_string(), vec!["x".to_string()]),
        ]
        .into_iter()
        .collect();
        assert!(load_order(&cyc).is_err());
    }

    #[test]
    fn softdep_violations_detected() {
        let order = vec!["b".to_string(), "a".to_string()];
        let sd = parse_modules_softdep("a pre: b\n");
        // a requires b before it; order has b before a → OK
        assert!(softdep_violations(&order, &sd).is_empty());
        let order2 = vec!["a".to_string(), "b".to_string()];
        let v = softdep_violations(&order2, &sd);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].1, "pre");
    }

    #[test]
    fn modalias_resolution() {
        let map = parse_modules_alias("pci:v00008086d* e1000e\npci:v00008086d* e1000\n");
        let hits = modules_for_alias(&map, "pci:v00008086d00010sv00008086sd0000bc0200sc00i00");
        assert_eq!(hits.len(), 2);
        assert!(modules_for_alias(&map, "usb:v1p2").is_empty());
    }
}
