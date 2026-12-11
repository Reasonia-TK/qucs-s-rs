//! Qucs Eqn assignments translated into SPICE parameters and Nutmeg vectors.

use crate::schematic::Schematic;
use crate::verilog_a::identifier;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

#[derive(Clone, Copy, PartialEq)]
enum Domain { Any, Frequency, Ac, Transient, Dc }

impl Domain {
    fn accepts(self, analysis: &str) -> bool {
        match self {
            Self::Any => matches!(analysis, ".AC" | ".TR" | ".DC"),
            Self::Frequency => matches!(analysis, ".AC" | ".NOISE"),
            Self::Ac => analysis == ".AC",
            Self::Transient => analysis == ".TR",
            Self::Dc => analysis == ".DC",
        }
    }
}

fn merge(a: Option<Domain>, b: Option<Domain>) -> Result<Option<Domain>, String> {
    use Domain::*;
    match (a, b) {
        (None | Some(Any), Some(domain)) | (Some(domain), None | Some(Any)) => Ok(Some(domain)),
        (None, None) => Ok(None),
        (Some(Frequency), Some(Ac)) | (Some(Ac), Some(Frequency)) => Ok(Some(Ac)),
        (Some(a), Some(b)) if a == b => Ok(Some(a)),
        _ => Err("equation combines vectors from different analyses".into()),
    }
}

struct Equation {
    name: String,
    expression: String,
    inputs: HashSet<String>,
    domain: Option<Domain>,
    export: bool,
}

#[derive(Default)]
pub(crate) struct Equations(Vec<Equation>);

fn tokens(expr: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0;
    for (i, ch) in expr.char_indices() {
        if ch.is_whitespace() || "+-*/^(),<>!?:=&|%".contains(ch) {
            if start < i {
                result.push(&expr[start..i]);
            }
            start = i + ch.len_utf8();
            if !ch.is_whitespace() {
                result.push(&expr[i..start]);
            }
        }
    }
    if start < expr.len() {
        result.push(&expr[start..]);
    }
    result
}

fn translate(name: &str, expr: &str, export: bool) -> Result<Equation, String> {
    if expr.trim().is_empty() || expr.contains(['\r', '\n', ';', '"', '\'', '[', ']', '{', '}']) {
        return Err("unsupported equation expression".into());
    }
    let mut result = Equation {
        name: name.to_owned(), expression: String::new(), inputs: HashSet::new(), domain: None, export,
    };
    let parts = tokens(expr);
    let mut i = 0;
    while i < parts.len() {
        let token = parts[i];
        let call = parts.get(i + 1) == Some(&"(");
        if call && matches!(token.to_ascii_lowercase().as_str(), "v" | "i") {
            let tail = &parts[i + 2..];
            let end = tail.iter().position(|&t| t == ")").ok_or("unclosed voltage or current reference")?;
            if end == 0 || tail[..end].contains(&"(") {
                return Err("invalid voltage or current reference".into());
            }
            result.domain = merge(result.domain, Some(Domain::Any))?;
            let _ = write!(result.expression, "{token}({})", tail[..end].join(""));
            i += end + 3;
            continue;
        }
        let node = token.rsplit_once('.').filter(|(n, _)| identifier(n));
        if let Some((node, suffix)) = node {
            let domain = match suffix {
                "v" | "i" => Domain::Ac,
                "Vt" | "It" => Domain::Transient,
                "V" | "I" => Domain::Dc,
                _ => return Err(format!("unsupported equation vector '{token}'")),
            };
            result.domain = merge(result.domain, Some(domain))?;
            if suffix.starts_with(['i', 'I']) {
                let _ = write!(result.expression, "i(V{node})");
            } else {
                let _ = write!(result.expression, "v({node})");
            }
        } else {
            let converted = match (token, call) {
                ("q", false) => "1.6021765e-19",
                ("kB", false) => "1.38065e-23",
                ("pi", false) => "3.1415926539",
                ("log10", true) => "log",
                ("step", true) => "stp",
                ("sign", true) => "sgn",
                ("frequency" | "acfrequency", false) => {
                    result.domain = merge(result.domain, Some(Domain::Frequency))?;
                    "frequency"
                }
                ("time", false) => {
                    result.domain = merge(result.domain, Some(Domain::Transient))?;
                    "time"
                }
                _ => {
                    if token.ends_with("#branch") {
                        result.domain = merge(result.domain, Some(Domain::Any))?;
                    } else if !call && identifier(token) {
                        result.inputs.insert(token.to_ascii_lowercase());
                    }
                    token
                }
            };
            result.expression.push_str(converted);
        }
        i += 1;
    }
    Ok(result)
}

impl Equations {
    pub(crate) fn parse(sch: &Schematic) -> Result<Self, String> {
        let mut pending = Vec::new();
        let mut names = HashSet::new();
        for c in sch.components.iter().filter(|c| c.typ == "Eqn" && c.active & 3 == 1) {
            let export = !c.props.last().is_some_and(|p| p.value.trim().eq_ignore_ascii_case("no"));
            for property in &c.props {
                let text = property.value.trim();
                if text.is_empty() || matches!(text.to_ascii_lowercase().as_str(), "yes" | "no") {
                    continue;
                }
                let (name, expr) = text.split_once('=').ok_or_else(|| format!("{}: expected an assignment in '{text}'", c.name))?;
                let name = name.trim();
                if !identifier(name) || !names.insert(name.to_ascii_lowercase()) {
                    return Err(format!("{}: invalid or duplicate equation name '{name}'", c.name));
                }
                pending.push(translate(name, expr, export).map_err(|e| format!("{} / {name}: {e}", c.name))?);
            }
        }
        // Preserve document order among independent assignments, allowing forward references.
        let mut resolved = HashMap::new();
        let mut ordered = Vec::new();
        while !pending.is_empty() {
            let mut i = 0;
            let before = pending.len();
            while i < pending.len() {
                if pending[i].inputs.iter().any(|n| names.contains(n) && !resolved.contains_key(n)) {
                    i += 1;
                    continue;
                }
                let mut eq = pending.remove(i);
                for input in &eq.inputs {
                    let other = resolved.get(input).copied().flatten();
                    eq.domain = merge(eq.domain, other).map_err(|e| format!("{}: {e}", eq.name))?;
                }
                resolved.insert(eq.name.to_ascii_lowercase(), eq.domain);
                ordered.push(eq);
            }
            if pending.len() == before {
                return Err(format!("cyclic equation references involving {}", pending[0].name));
            }
        }
        Ok(Self(ordered))
    }

    pub(crate) fn write_params(&self, out: &mut String) {
        for eq in self.0.iter().filter(|eq| eq.domain.is_none()) {
            let _ = writeln!(out, ".PARAM {}={{{}}}", eq.name, eq.expression);
        }
    }

    pub(crate) fn write_results(
        &self, out: &mut String, analysis: &str, sweep_values: &HashMap<String, String>,
    ) -> Vec<String> {
        if !self.0.iter().any(|eq| eq.domain.is_some_and(|d| d.accepts(analysis))) {
            return Vec::new();
        }
        let mut exports = Vec::new();
        for eq in self.0.iter().filter(|eq| eq.domain.is_none_or(|d| d.accepts(analysis))) {
            let expr = sweep_values.get(&eq.name.to_ascii_lowercase()).cloned()
                .unwrap_or_else(|| eq.expression.replace("stp(", "u("));
            let _ = writeln!(out, "let {} = {expr}", eq.name);
            if eq.domain.is_some() && eq.export {
                exports.push(eq.name.clone());
            }
        }
        exports
    }
}
