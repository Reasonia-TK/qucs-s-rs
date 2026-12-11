//! Qucs-S Verilog-A symbol sidecars and the corresponding ngspice OSDI files.

use crate::library::{Pen, Prim, SymbolShape};
use crate::qlib::{Param, ParsedSymbol};
use crate::schematic::{Component, Prop};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct Property {
    name: String,
    value: String,
    #[serde(default)]
    display: String,
    #[serde(default)]
    desc: String,
}

#[derive(Deserialize)]
struct Painting {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default)]
    x1: f64,
    #[serde(default)]
    y1: f64,
    #[serde(default)]
    x2: f64,
    #[serde(default)]
    y2: f64,
    #[serde(default)]
    thick: f64,
    #[serde(default)]
    color: String,
}

#[derive(Deserialize)]
struct Sidecar {
    #[serde(rename = "Model")]
    model: String,
    #[serde(default)]
    property: Vec<Property>,
    paintings: Vec<Painting>,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    #[serde(default)]
    tx: f64,
    #[serde(default)]
    ty: f64,
}

pub(crate) fn identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(crate) fn symbol_path(dir: &Path, model: &str) -> Option<PathBuf> {
    if !identifier(model) {
        return None;
    }
    let path = dir.join(format!("{model}_symbol.json"));
    path.is_file().then_some(path)
}

pub(crate) fn model_path(dir: &Path, model: &str) -> Option<PathBuf> {
    if !identifier(model) {
        return None;
    }
    let name = format!("{model}.osdi");
    let path = dir.join(&name);
    if path.is_file() {
        return Some(path);
    }
    std::env::var_os("NGSPICE_OSDI_DIR").map(|dir| PathBuf::from(dir).join(name)).filter(|p| p.is_file())
}

pub(crate) fn new_component(path: &Path, model: &str, name: &str, x: i32, y: i32) -> Result<Component, String> {
    let symbol = read_symbol(path, model)?;
    Ok(Component {
        typ: model.into(), name: name.into(), active: 1, x, y,
        tx: symbol.shape.tx.round() as i32, ty: symbol.shape.ty.round() as i32,
        rotate: 0, mirror: 0,
        props: symbol.params.into_iter().map(|param| Prop {
            value: param.default, display: if param.show { "1" } else { "0" }.into(),
        }).collect(),
    })
}

// Qucs-S symbol generators emit trailing commas, including the project examples.
fn remove_trailing_commas(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut quoted = false;
    let mut escaped = false;
    for (i, ch) in text.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
        } else if ch == '"' {
            quoted = true;
        } else if ch == ',' && text[i + 1..].trim_start().starts_with(['}', ']']) {
            continue;
        }
        cleaned.push(ch);
    }
    cleaned
}

pub(crate) fn read_symbol(path: &Path, model: &str) -> Result<ParsedSymbol, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let value = serde_json::from_str::<serde_json::Value>(&text)
        .or_else(|_| serde_json::from_str(&remove_trailing_commas(&text)))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut sidecar: Sidecar = serde_json::from_value(value).map_err(|e| format!("{}: {e}", path.display()))?;
    if sidecar.model != model {
        return Err(format!("{} declares model '{}', expected '{model}'", path.display(), sidecar.model));
    }
    let ports: Vec<_> = sidecar.paintings.iter().filter(|p| p.kind == "portsymbol").map(|p| [p.x, p.y]).collect();
    if ports.is_empty() {
        return Err(format!("{} has no model pins", path.display()));
    }
    let mut params = Vec::new();
    let mut names = std::collections::HashSet::new();
    for property in sidecar.property.drain(..) {
        if !identifier(&property.name) || !names.insert(property.name.to_ascii_lowercase()) {
            return Err(format!("{} has an invalid or duplicate model parameter '{}'", path.display(), property.name));
        }
        params.push(Param {
            name: property.name, default: property.value,
            show: property.display != "false", description: property.desc,
        });
    }
    let mut prims: Vec<_> = sidecar.paintings.into_iter().filter(|p| p.kind == "line").map(|p| Prim::Line {
        x1: p.x1, y1: p.y1, x2: p.x2, y2: p.y2,
        pen: Pen { color: p.color, width: p.thick.max(1.0), style: "SolidLine".into() },
    }).collect();
    if prims.is_empty() {
        prims.push(Prim::Rect {
            x: sidecar.x1, y: sidecar.y1, w: sidecar.x2 - sidecar.x1, h: sidecar.y2 - sidecar.y1,
            pen: Pen { color: "#000080".into(), width: 1.0, style: "SolidLine".into() }, brush: None,
        });
    }
    Ok(ParsedSymbol {
        pin_names: (1..=ports.len()).map(|n| n.to_string()).collect(),
        shape: SymbolShape {
            prims, ports, bbox: [sidecar.x1, sidecar.y1, sidecar.x2, sidecar.y2],
            tx: sidecar.tx, ty: sidecar.ty, rotated: 0,
        },
        params,
        id_prefix: model.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_sidecar_pin_order_and_uses_compiled_model_with_spaces_in_path() {
        let dir = tempfile::Builder::new().prefix("qucs va ").tempdir().unwrap();
        let model = "resistor_va";
        let symbol = dir.path().join("resistor_va_symbol.json");
        let binary = dir.path().join("resistor_va.osdi");
        std::fs::write(&symbol, r#"{
            "Model":"resistor_va", "tx":0, "ty":0,
            "property":[{"name":"rsh","value":"200","display":"true"},],
            "paintings":[{"type":"portsymbol","x":30,"y":0},{"type":"portsymbol","x":-30,"y":0},],
            "x1":-30,"y1":-12,"x2":30,"y2":12,"tx":-20,
        }"#).unwrap();
        std::fs::write(&binary, b"not loaded for netlist generation").unwrap();
        let mut schematic = crate::schematic::Schematic::new_empty("sidecar");
        schematic.components.push(new_component(&symbol, model, "RV1", 100, 100).unwrap());
        let conn = crate::netlist::Connectivity::build(&schematic, Some(dir.path()));
        assert_eq!(conn.find_pin("RV1.1").unwrap().x, 130);
        assert_eq!(conn.find_pin("RV1.2").unwrap().x, 70);
        let deck = crate::spice::build(&schematic, &conn, "sidecar", Some(dir.path()), crate::spice::Mode::OperatingPoint)
            .unwrap().text;
        assert!(deck.contains("N_RV1 _net1 _net2 qucs_rs_osdi_RV1"));
        assert!(deck.contains(".MODEL qucs_rs_osdi_RV1 resistor_va rsh=200"));
        assert!(deck.lines().any(|line| line.starts_with("pre_osdi '") && line.ends_with("/resistor_va.osdi'")));
    }
}
