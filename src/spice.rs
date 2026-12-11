//! Built-in ngspice netlister. It follows Qucs-S' own translation rules
//! (`spice_netlist()` of each component, `Ngspice::createNetlist`) so the result
//! matches `qucs-s -n --ngspice` closely, but needs no Qucs-S installation.
//!
//! Components it does not know are reported, and `sim::netlist` then falls back
//! to qucs-s when it is installed.

use crate::library::lib;
use crate::netlist::Connectivity;
use crate::schematic::{Component, Schematic};
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// What the netlist should run.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    /// The simulations placed on the schematic.
    Simulations,
    /// Only a DC operating point, printing every node voltage and branch current.
    OperatingPoint,
}

pub struct Netlist {
    pub text: String,
    /// SPICE node name of every net of the top-level schematic (index = net index).
    pub node_names: Vec<String>,
}

#[derive(Debug)]
pub enum BuildError {
    Unsupported(Vec<String>),
    Invalid(String),
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(parts) => write!(f, "the built-in netlister cannot translate: {}", parts.join(", ")),
            Self::Invalid(error) => f.write_str(error),
        }
    }
}

pub const OP_OUTPUT: &str = "spice4qucs.op.ngspice.dc.print";

/// Analysis types the built-in netlister translates.
pub const SUPPORTED_SIMS: [&str; 5] = [".AC", ".TR", ".DC", ".NOISE", ".SP"];
/// Component types the built-in netlister translates.
pub const SUPPORTED_COMPONENTS: [&str; 31] = [
    "R", "C", "L", "GND", "Vdc", "Idc", "Vac", "Iac", "Vpulse", "Ipulse", "Vrect", "Irect", "Diode", "_BJT", "_MOSFET", "JFET", "OpAmp", "VCVS", "VCCS", "CCVS", "CCCS", "IProbe", "VProbe",
    "S4Q_Ieqndef", "src_eqndef", "S4Q_V", "S4Q_I", "Sub", "Port", "COAX", "Pac",
];
/// Whether the built-in netlister translates this component or simulation type.
pub fn is_supported(typ: &str) -> bool {
    SUPPORTED_COMPONENTS.contains(&typ) || SUPPORTED_SIMS.contains(&typ) || PASSIVE_BLOCKS.contains(&typ) || matches!(typ, ".SW" | "Lib")
}

/// Non-electrical blocks that are understood (or safely ignored).
const PASSIVE_BLOCKS: [&str; 4] = ["NutmegEq", "SpicePar", "Eqn", "GND"];

fn is_active(c: &Component) -> bool {
    c.active & 3 == 1
}

/// `spicecompat::normalize_value`: drop units, M -> Meg, wrap variables in braces.
pub fn normalize_value(v: &str) -> String {
    let s: String = v.chars().filter(|c| *c != ' ').collect();
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s;
    }
    let number = s.trim_start_matches(['+', '-']);
    let digit = number.starts_with(|ch: char| ch.is_ascii_digit())
        || number.strip_prefix('.').is_some_and(|n| n.starts_with(|ch: char| ch.is_ascii_digit()));
    // same order as the regular expressions in Qucs-S
    let unit = ["Ohm", "F", "H", "V", "A", "Hz", "S", "s"].into_iter().find(|u| digit && s.len() > u.len() && s.ends_with(u));
    let out = if let Some(u) = unit {
        s[..s.len() - u.len()].replace('M', "Meg")
    } else if digit && s.ends_with("dBm") {
        s[..s.len() - 3].to_string()
    } else if s.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false) {
        format!("{{{s}}}")
    } else {
        s.clone()
    };
    out.to_uppercase()
}

/// Number formatting like Qt's `QString::arg(double)` (`%g`, 6 significant digits).
pub fn gnum(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    if !x.is_finite() {
        return x.to_string();
    }
    let exp = x.abs().log10().floor() as i32;
    if (-4..6).contains(&exp) {
        let decimals = (5 - exp).max(0) as usize;
        let s = format!("{x:.decimals$}");
        let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
        s
    } else {
        let s = format!("{x:.5e}");
        let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
        let m = if m.contains('.') { m.trim_end_matches('0').trim_end_matches('.') } else { m };
        let e: i32 = e.parse().unwrap_or(0);
        format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
    }
}

fn num(v: &str) -> f64 {
    crate::rftools::parse_value(v).unwrap_or(0.0)
}

/// Property names of a component (by position).
fn prop_names(c: &Component) -> Vec<String> {
    (0..c.props.len()).map(|i| crate::library::prop_name(c, i)).collect()
}

/// Property value by name; the library default when the file does not have it.
fn prop(c: &Component, name: &str) -> String {
    let info = lib().info(&c.typ);
    if let Some(info) = info {
        if let Some(k) = info.props.iter().position(|p| p.name == name) {
            if let Some(p) = c.props.get(k) {
                return p.value.clone();
            }
            return info.props[k].default.clone();
        }
    }
    String::new()
}

fn prop_at(c: &Component, i: usize) -> String {
    c.props.get(i).map(|p| p.value.clone()).unwrap_or_else(|| lib().info(&c.typ).and_then(|i2| i2.props.get(i)).map(|p| p.default.clone()).unwrap_or_default())
}

/// `check_refdes`: prefix the SPICE letter unless the name already starts with it.
fn refdes(name: &str, letter: &str) -> String {
    if name.get(..letter.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(letter)) {
        name.to_string()
    } else {
        format!("{letter}{name}")
    }
}

/// The primary ngspice element name emitted for a supported component.
pub(crate) fn component_refdes(typ: &str, name: &str) -> Option<String> {
    let letter = match typ {
        "R" | "C" | "L" => typ,
        "Vdc" | "Vac" | "Vpulse" | "Vrect" | "S4Q_V" => "V",
        "Idc" | "Iac" | "Ipulse" | "Irect" | "S4Q_I" => "I",
        "Diode" => "D",
        "_BJT" => "Q",
        "_MOSFET" => "M",
        "JFET" => "J",
        "VCVS" => "E",
        "VCCS" => "G",
        "CCVS" => "H",
        "CCCS" => "F",
        "S4Q_Ieqndef" | "src_eqndef" => "B",
        "OpAmp" => return Some(format!("B_{name}")),
        "IProbe" | "Pac" => return Some(format!("V{name}")),
        "VProbe" => return Some(format!("E{name}")),
        "Sub" | "COAX" | "Lib" => return Some(format!("X{name}")),
        _ => return None,
    };
    Some(refdes(name, letter))
}

fn register_device(ids: &mut HashMap<String, String>, id: &str, name: &str) -> Result<(), BuildError> {
    if let Some(previous) = ids.insert(id.to_ascii_lowercase(), name.to_string()) {
        return Err(BuildError::Invalid(format!(
            "duplicate SPICE element '{id}' from components '{previous}' and '{name}'"
        )));
    }
    Ok(())
}

/// `key=value ` for every property not in `skip`, renaming per `rename`.
fn param_list(c: &Component, skip: &[&str], rename: &[(&str, &str)], drop_zero_ikf: bool) -> String {
    let mut s = String::new();
    for (k, n) in prop_names(c).iter().enumerate() {
        if skip.contains(&n.as_str()) {
            continue;
        }
        let v = prop_at(c, k);
        if drop_zero_ikf && n == "Ikf" && v.trim() == "0" {
            continue;
        }
        let name = rename.iter().find(|r| r.0 == n).map(|r| r.1).unwrap_or(n);
        let _ = write!(s, "{name}={} ", normalize_value(&v));
    }
    s
}

struct Ctx<'a> {
    dir: Option<&'a Path>,
    depth: usize,
    /// subcircuit definitions: file -> (subckt name, text)
    subckts: Vec<(PathBuf, String, String)>,
    library_models: HashMap<(PathBuf, String), (String, String)>,
    osdi_models: BTreeSet<PathBuf>,
    unsupported: BTreeSet<String>,
    needs_coax: bool,
}

fn pac_source(c: &Component, device: &str, pos: &str, neg: &str) -> Result<String, String> {
    let z = normalized_sweep_value(&prop(c, "Z")).filter(|&z| z > 0.0)
        .ok_or("port impedance must be a positive number")?;
    let port = prop(c, "Num").trim().parse::<u32>().ok().filter(|&n| n > 0)
        .ok_or("port number must be a positive integer")?;
    // Qucs-S 26.2 inserts Phase before the three trailing source options.
    let (phase, enable_tran, load_only) = if c.props.len() >= 8 {
        (prop_at(c, 4), prop_at(c, 6), prop_at(c, 7))
    } else {
        ("0".into(), prop(c, "EnableTran"), prop(c, "LoadOnly"))
    };
    let power = prop(c, "P");
    let power = power.trim();
    if power.is_empty() || load_only == "true" {
        return Ok(format!("{device} {pos} {neg} dc 0 ac 0 portnum {port} z0 {z}\n"));
    }
    let dbm = power.strip_suffix("dBm").unwrap_or(power).trim().parse::<f64>()
        .ok().filter(|n| n.is_finite()).ok_or("built-in Pac requires a single numeric power in dBm")?;
    let v = (8.0 * z / 1000.0).sqrt() * 10f64.powf(dbm / 20.0);
    if !v.is_finite() {
        return Err("Pac amplitude is out of range".into());
    }
    let mut line = format!("{device} {pos} {neg} dc 0 ac {v}");
    if enable_tran == "true" {
        let f = normalized_sweep_value(&prop(c, "f")).filter(|&f| f >= 0.0)
            .ok_or("built-in Pac requires a single numeric transient frequency")?;
        let phase = phase.trim().parse::<f64>().ok().filter(|n| n.is_finite())
            .ok_or("built-in Pac requires a single numeric transient phase")?;
        let _ = write!(line, " SIN(0 {v} {f} 0 0 {phase})");
    }
    let _ = writeln!(line, " portnum {port} z0 {z}");
    Ok(line)
}

/// Netlist the components of one schematic level. `nodes[pin]` gives a pin's node.
fn components(sch: &Schematic, node: &dyn Fn(usize, usize) -> String, cx: &mut Ctx, out: &mut String) -> Result<(), BuildError> {
    let mut ids = HashMap::new();
    for (ci, c) in sch.components.iter().enumerate() {
        if !is_active(c) {
            if c.active & 3 == 2 {
                cx.unsupported.insert(format!("{} (shorted component)", c.name));
            }
            continue;
        }
        let t = c.typ.as_str();
        if t.starts_with('.') || PASSIVE_BLOCKS.contains(&t) || t == "Port" || crate::library::is_text_block(t) {
            continue;
        }
        let n = |k: usize| node(ci, k);
        let name = c.name.as_str();
        let device = component_refdes(t, name);
        if let Some(id) = &device {
            register_device(&mut ids, id, name)?;
        }
        let device = device.as_deref().unwrap_or_default();
        let v0 = || normalize_value(&prop_at(c, 0));
        match t {
            "R" => {
                let mut s = format!("{} {} {}  {}", device, n(0), n(1), v0());
                let tc1 = prop(c, "Tc1");
                let tc2 = prop(c, "Tc2");
                if !tc1.is_empty() {
                    let _ = write!(s, " tc1={tc1}");
                }
                if !tc2.is_empty() {
                    let _ = write!(s, " tc2={tc2}");
                }
                let _ = writeln!(out, "{s} ");
            }
            "C" | "L" => {
                let mut s = format!("{} {} {}  {} ", device, n(0), n(1), v0());
                let ic: String = prop_at(c, 1).chars().filter(|c| *c != ' ').collect::<String>().to_uppercase();
                if !ic.is_empty() {
                    let _ = write!(s, " IC={ic}");
                }
                let _ = writeln!(out, "{s}");
            }
            "Vdc" => {
                let _ = writeln!(out, "{} {} {} DC {}", device, n(0), n(1), v0());
            }
            "Idc" => {
                let _ = writeln!(out, "{} {} {} DC {}", device, n(1), n(0), v0());
            }
            "Pac" => match pac_source(c, device, &n(0), &n(1)) {
                Ok(line) => out.push_str(&line),
                Err(error) => { cx.unsupported.insert(format!("{} ({error})", c.name)); }
            },
            "Vac" | "Iac" => {
                let (a, b, off) = if t == "Vac" { (n(0), n(1), "VO") } else { (n(1), n(0), "IO") };
                let amp = v0();
                let freq = normalize_value(&prop_at(c, 1));
                let nz = |s: String| if s.is_empty() { "0".to_string() } else { s };
                let phase = nz(prop_at(c, 2).replace(' ', ""));
                let theta = nz(prop_at(c, 3).replace(' ', ""));
                let o = normalize_value(&prop(c, off));
                let td = normalize_value(&prop(c, "TD"));
                let _ = writeln!(out, "{} {} {} DC {o} SIN({o} {amp} {freq} {td} {theta} {phase}) AC {amp} ACPHASE {phase}", device, a, b);
            }
            "Vpulse" | "Ipulse" => {
                let (a, b) = if t == "Vpulse" { (n(0), n(1)) } else { (n(1), n(0)) };
                let lo = v0();
                let hi = normalize_value(&prop_at(c, 1));
                let tr = normalize_value(&prop_at(c, 4));
                let tf = normalize_value(&prop_at(c, 5));
                let t1 = normalize_value(&prop(c, "T1"));
                let t2 = normalize_value(&prop(c, "T2"));
                let _ = writeln!(out, "{} {a} {b} DC 0 PULSE({lo} {hi} {t1} {tr} {tf} {{({t2})-({t1})-({tr})-({tf})}}) AC 0", device);
            }
            "Vrect" => {
                let u = v0();
                let td = normalize_value(&prop_at(c, 5));
                let tr = normalize_value(&prop_at(c, 3));
                let tf = normalize_value(&prop_at(c, 4));
                let u0 = normalize_value(&prop(c, "U0"));
                let th = normalize_value(&prop(c, "TH"));
                let tl = normalize_value(&prop(c, "TL"));
                let _ = writeln!(out, "{} {} {} DC 0 PULSE( {u0} {u} {td} {tr} {tf} {th} {{({th})+({tl})+({tr})+({tf})}} )  AC 0", device, n(0), n(1));
            }
            "Irect" => {
                let u = v0();
                let td = normalize_value(&prop_at(c, 5));
                let tr = normalize_value(&prop_at(c, 3));
                let tf = normalize_value(&prop_at(c, 4));
                let th = num(&prop_at(c, 1));
                let per = num(&prop_at(c, 2)) + th + num(&prop_at(c, 3)) + num(&prop_at(c, 4));
                let _ = writeln!(out, "{} {} {} DC 0 PULSE( 0  -{u} {td} {tr} {tf} {} {})  AC 0", device, n(0), n(1), gnum(th), gnum(per));
            }
            "Diode" => {
                let skip = ["Cp", "Isr", "Nr", "Ffe", "Temp", "Area", "Symbol", "UseGlobTemp", "LibName", "CompName"];
                let par = param_list(c, &skip, &[("Tbv", "Tcv")], true);
                let mut s = format!("{} {} {}", device, n(1), n(0));
                if prop(c, "UseGlobTemp") == "yes" {
                    let _ = writeln!(s, " DMOD_{name} AREA={}", prop(c, "Area"));
                } else {
                    let _ = writeln!(s, " DMOD_{name} AREA={} Temp={}", prop(c, "Area"), prop(c, "Temp"));
                }
                let _ = writeln!(s, ".MODEL DMOD_{name} D ({par})");
                out.push_str(&s);
            }
            "_BJT" => {
                let skip = ["Type", "Area", "Temp", "Ffe", "Kb", "Ab", "Fb", "UseGlobTemp", "LibName", "CompName"];
                let par = param_list(c, &skip, &[], false);
                let mut s = format!("{} {} {} {}", device, n(1), n(0), n(2));
                if prop(c, "UseGlobTemp") == "yes" {
                    let _ = writeln!(s, " QMOD_{name} AREA={}", prop(c, "Area"));
                } else {
                    let _ = writeln!(s, " QMOD_{name} AREA={} TEMP={}", prop(c, "Area"), prop(c, "Temp"));
                }
                let _ = writeln!(s, ".MODEL QMOD_{name} {} ({par})", prop(c, "Type"));
                out.push_str(&s);
            }
            "_MOSFET" => {
                let mut skip = vec!["Type", "Temp", "L", "W", "Ad", "As", "Pd", "Ps", "Rg", "N", "Tt", "Nrd", "Nrs", "Ffe", "UseGlobTemp", "LibName", "CompName"];
                for p in ["Nsub", "Nss"] {
                    if num(&prop(c, p)) == 0.0 {
                        skip.push(p);
                    }
                }
                let par = param_list(c, &skip, &[], false);
                let typ = prop(c, "Type").chars().next().map(|ch| ch.to_ascii_uppercase()).unwrap_or('N');
                let g = |p: &str| normalize_value(&prop(c, p));
                let mut s = format!("{} {} {} {} {}", device, n(1), n(0), n(2), n(2));
                let _ = write!(s, " MMOD_{name} L={} W={} Ad={} As={} Pd={} Ps={}", g("L"), g("W"), g("Ad"), g("As"), g("Pd"), g("Ps"));
                if prop(c, "UseGlobTemp") == "yes" {
                    s.push('\n');
                } else {
                    let _ = writeln!(s, " Temp={}", prop(c, "Temp"));
                }
                let _ = writeln!(s, ".MODEL MMOD_{name} {typ}MOS ({par})");
                out.push_str(&s);
            }
            "JFET" => {
                let skip = ["Type", "Area", "Temp", "Ffe", "N", "Isr", "Nr", "M", "Xti", "Betatce", "UseGlobTemp", "LibName", "CompName"];
                let par = param_list(c, &skip, &[("Vt0tc", "Tcv")], false);
                let typ = prop(c, "Type").chars().next().map(|ch| ch.to_ascii_uppercase()).unwrap_or('N');
                let mut s = format!("{} {} {} {}", device, n(1), n(0), n(2));
                if prop(c, "UseGlobTemp") == "yes" {
                    let _ = writeln!(s, " JMOD_{name} {}", prop(c, "Area"));
                } else {
                    let _ = writeln!(s, " JMOD_{name} {} TEMP={}", prop(c, "Area"), prop(c, "Temp"));
                }
                let _ = writeln!(s, ".MODEL JMOD_{name} {typ}JF ({par})");
                out.push_str(&s);
            }
            "OpAmp" => {
                let (im, ip, o) = (n(0), n(1), n(2));
                let g = v0();
                let vm = normalize_value(&prop_at(c, 1));
                let x = format!("{g}*V({ip},{im})");
                let _ = writeln!(out, "{device} {o} 0 V = {x}*u({vm}-{x})*u({x}-(-{vm}))+{vm}*u({x}-{vm})+(-{vm})*u((-{vm})-{x})");
            }
            "VCVS" | "VCCS" => {
                let val = if t == "VCVS" { prop_at(c, 0) } else { v0() };
                let _ = writeln!(out, "{} {} {} {} {} {val}", device, n(1), n(2), n(0), n(3));
            }
            "CCVS" | "CCCS" => {
                register_device(&mut ids, &format!("V{name}"), name)?;
                let _ = writeln!(out, "{} {} {}  V{name} {}", device, n(1), n(2), v0());
                let _ = writeln!(out, "V{name} {} {} DC 0", n(0), n(3));
            }
            "IProbe" => {
                let _ = writeln!(out, "{device} {} {} DC 0", n(0), n(1));
            }
            "VProbe" => {
                register_device(&mut ids, &format!("R{name}{name}"), name)?;
                register_device(&mut ids, &format!("R{name}{}", n(0)), name)?;
                let _ = writeln!(out, "{device} {name} 0 {} {} 1.0\nR{name}{name} {name} 0 1E8\nR{name}{} {} {} 1E8", n(0), n(1), n(0), n(0), n(1));
            }
            "S4Q_Ieqndef" | "src_eqndef" => {
                let var = if t == "S4Q_Ieqndef" { "I" } else { "V" };
                let mut s = format!("{} {}  {} ", device, n(0), n(1));
                let _ = write!(s, " {var} = {} ", prop_at(c, 0));
                for k in 1..5 {
                    let l = prop_at(c, k);
                    if !l.is_empty() {
                        let _ = write!(s, "\n{l}");
                    }
                }
                let _ = writeln!(out, "{s}");
            }
            "S4Q_V" | "S4Q_I" => {
                let mut s = format!("{} {}  {} ", device, n(0), n(1));
                for k in 0..5 {
                    let l = prop_at(c, k);
                    if !l.is_empty() {
                        if k > 0 {
                            s.push('\n');
                        }
                        s.push_str(&l);
                    }
                }
                let _ = writeln!(out, "{s}");
            }
            "COAX" => {
                cx.needs_coax = true;
                let _ = write!(out, "{device} {} 0 {} 0 qucs_rs_coax", n(0), n(1));
                for (parameter, property) in [
                    ("De", "D"), ("Di", "d"), ("L", "L"), ("er", "er"),
                    ("mur", "mur"), ("rho", "rho"), ("tand", "tand"),
                ] {
                    let value = normalize_value(&prop(c, property));
                    let _ = write!(out, " {parameter}={value}");
                }
                out.push('\n');
            }
            "Sub" => match subcircuit(c, cx) {
                Ok((sub_name, npins)) => {
                    let mut s = device.to_string();
                    for k in 0..npins {
                        let _ = write!(s, " {}", n(k));
                    }
                    let _ = writeln!(out, "{s} {sub_name}");
                }
                Err(BuildError::Unsupported(parts)) => cx.unsupported.extend(parts),
                Err(error) => return Err(error),
            },
            "Lib" => match library_instance(c, cx, device, n) {
                Ok(instance) => out.push_str(&instance),
                Err(error) => { cx.unsupported.insert(format!("{} ({error})", c.name)); }
            },
            _ => {
                if let Some(symbol) = cx.dir.and_then(|dir| crate::verilog_a::symbol_path(dir, t)) {
                    let shape = crate::verilog_a::read_symbol(&symbol, t).map_err(BuildError::Invalid)?;
                    let dir = symbol.parent().unwrap_or(Path::new("."));
                    let osdi = crate::verilog_a::model_path(dir, t).ok_or_else(|| BuildError::Invalid(format!(
                        "{} needs {t}.osdi. Compile the model with OpenVAF and put it beside {} or set NGSPICE_OSDI_DIR.",
                        c.name, symbol.display()
                    )))?;
                    cx.osdi_models.insert(crate::sim::canonical(&osdi).map_err(BuildError::Invalid)?);
                    let instance = format!("N_{}", c.name);
                    register_device(&mut ids, &instance, &c.name)?;
                    let model = format!("qucs_rs_osdi_{}", c.name);
                    let _ = write!(out, "{instance}");
                    for pin in 0..shape.shape.ports.len() {
                        let _ = write!(out, " {}", n(pin));
                    }
                    let _ = writeln!(out, " {model}");
                    let _ = write!(out, ".MODEL {model} {t}");
                    if c.props.len() > shape.params.len() {
                        return Err(BuildError::Invalid(format!("{} has more properties than {}", c.name, symbol.display())));
                    }
                    for (i, param) in shape.params.iter().enumerate() {
                        let value = c.props.get(i).map_or(param.default.as_str(), |p| p.value.as_str());
                        let _ = write!(out, " {}={}", param.name, normalize_value(value));
                    }
                    out.push('\n');
                } else {
                    cx.unsupported.insert(t.to_string());
                }
            }
        }
    }
    if let Some(dir) = cx.dir {
        crate::sim::bind_project_spice_files(out, dir).map_err(BuildError::Invalid)?;
    }
    Ok(())
}

/// SPICE node name for every net.
fn node_names(sch: &Schematic, conn: &Connectivity) -> Result<Vec<String>, BuildError> {
    let mut used = HashMap::new();
    let names = conn.nets.iter().map(|net| {
        let name = if net.name.eq_ignore_ascii_case("gnd") {
            "0".to_string()
        } else {
            net.name.split_whitespace().collect::<Vec<_>>().join("_")
        };
        if let Some(previous) = used.insert(name.to_ascii_lowercase(), net.name.as_str()) {
            return Err(BuildError::Invalid(format!(
                "nets '{previous}' and '{}' both produce SPICE node '{name}'; rename one of the net labels",
                net.name
            )));
        }
        Ok(name)
    }).collect::<Result<_, _>>()?;
    for probe in sch.components.iter().filter(|c| c.typ == "VProbe" && is_active(c)) {
        let key = probe.name.to_ascii_lowercase();
        if key == "0" || key == "gnd" {
            return Err(BuildError::Invalid(format!(
                "voltage probe '{}' uses a reserved SPICE ground node; rename the probe",
                probe.name
            )));
        }
        if let Some(net) = used.get(&key) {
            return Err(BuildError::Invalid(format!(
                "voltage probe '{}' and net '{net}' share a SPICE node; rename the probe or the net label",
                probe.name
            )));
        }
    }
    Ok(names)
}

/// Qucs-S passes through ambiguous labels too. Check the same schematic and
/// subcircuit net names before delegating the ngspice export to it.
pub(crate) fn validate_qucs_input(
    path: &Path,
    check_version: impl Fn(&Path, &str) -> Result<(), String>,
) -> Result<(), String> {
    let bytes = crate::schematic::read_file(path)?
        .ok_or_else(|| format!("schematic not found: {}", path.display()))?;
    let Ok(sch) = Schematic::parse(&String::from_utf8_lossy(&bytes)) else {
        // Let Qucs-S diagnose or load a format the built-in parser cannot read.
        return Ok(());
    };
    let validate = |path: &Path, sch: &Schematic| {
        check_version(path, &sch.version)?;
        let conn = Connectivity::build(sch, path.parent());
        node_names(sch, &conn).map(|_| ()).map_err(|error| format!("{}: {error}", path.display()))
    };
    validate(path, &sch)?;
    for (file, bytes) in crate::hier::schematic_sources(path, &bytes)? {
        if let Some(bytes) = bytes {
            if let Ok(sub) = Schematic::parse(&String::from_utf8_lossy(&bytes)) {
                validate(&file, &sub)?;
            }
        }
    }
    Ok(())
}

fn write_parameters(sch: &Schematic, out: &mut String) {
    for c in sch.components.iter().filter(|c| c.typ == "SpicePar" && is_active(c)) {
        for p in &c.props {
            let value = p.value.trim();
            if !value.is_empty() {
                let _ = writeln!(out, ".PARAM {value}");
            }
        }
    }
}

fn resolve(file: &str, dir: Option<&Path>) -> PathBuf {
    let p = Path::new(file);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        dir.map(|d| d.join(p)).unwrap_or_else(|| p.to_path_buf())
    }
}

fn library_instance(
    c: &Component, cx: &mut Ctx<'_>, device: &str, node: impl Fn(usize) -> String,
) -> Result<String, String> {
    let (lib, component) = crate::qlib::component_model(c).ok_or("library component not found")?;
    if !lib.ngspice_ok || !component.has_spice {
        return Err("library component has no compatible SPICE model".into());
    }
    let pins = component.symbol.shape.ports.len();
    let key = (lib.path.clone(), component.name.clone());
    if !cx.library_models.contains_key(&key) {
        let model = crate::qlib::inline_spice_model(lib, component)?;
        let name = format!("qucs_rs_lib_{}", cx.library_models.len() + 1);
        let model = local_library_subcircuit(&model, &name, pins)?;
        cx.library_models.insert(key.clone(), (name, model));
    }
    let (name, _) = &cx.library_models[&key];
    let mut instance = format!("{device} 0");
    for i in 0..pins {
        let _ = write!(instance, " {}", node(i));
    }
    let _ = write!(instance, " {name}");
    for (param, value) in component.symbol.params.iter().zip(c.props.iter().skip(2)) {
        let _ = write!(instance, " {}={}", param.name, normalize_value(&value.value));
    }
    instance.push('\n');
    Ok(instance)
}

fn local_library_subcircuit(model: &str, name: &str, pins: usize) -> Result<String, String> {
    let mut inside = false;
    let mut complete = false;
    let mut body = String::new();
    let mut lines = model.lines().peekable();
    while let Some(line) = lines.next() {
        let mut tokens = line.split_whitespace();
        let directive = tokens.next().unwrap_or("").to_ascii_lowercase();
        match directive.as_str() {
            ".subckt" if !inside && !complete => {
                let original = tokens.next().ok_or("missing library subcircuit name")?;
                let args = line.trim_start().split_once(char::is_whitespace)
                    .and_then(|(_, rest)| rest.trim_start().strip_prefix(original))
                    .ok_or("missing library subcircuit pin declaration")?;
                if lines.peek().is_some_and(|line| line.trim_start().starts_with('+')) {
                    return Err("library subcircuit has a continued pin declaration".into());
                }
                let terminals = tokens.take_while(|arg| !arg.contains('=') && !arg.eq_ignore_ascii_case("params:")).count();
                if terminals != pins + 1 || pins == 0 {
                    return Err("library model pins do not match its symbol and ground pin".into());
                }
                let _ = writeln!(body, ".SUBCKT {name}{args}");
                inside = true;
            }
            ".ends" if inside => {
                let _ = writeln!(body, ".ENDS {name}");
                inside = false;
                complete = true;
            }
            "" => {}
            comment if comment.starts_with('*') => {
                let _ = writeln!(body, "{line}");
            }
            ".subckt" | ".ends" | ".include" | ".inc" | ".incpslt" | ".inclt" | ".lib" | ".control" | ".endc" | ".end" => {
                return Err("expected a single self-contained SPICE subcircuit".into());
            }
            _ if inside => {
                let _ = writeln!(body, "{line}");
            }
            _ => return Err("expected a single self-contained SPICE subcircuit".into()),
        }
    }
    if !complete {
        return Err("library model is missing a complete .SUBCKT/.ENDS block".into());
    }
    Ok(body)
}

/// Define (once) the `.SUBCKT` of a `Sub` component; returns its name and pin count.
fn subcircuit(c: &Component, cx: &mut Ctx) -> Result<(String, usize), BuildError> {
    let file = c.props.first().map(|p| p.value.clone()).unwrap_or_default();
    let path = resolve(&file, cx.dir);
    if let Some((_, n, text)) = cx.subckts.iter().find(|s| s.0 == path) {
        let pins = text.lines().next().map(|l| l.split_whitespace().count().saturating_sub(2)).unwrap_or(0);
        return Ok((n.clone(), pins));
    }
    if cx.depth > 8 {
        return Err(BuildError::Unsupported(vec![format!("{} (subcircuits nested too deep)", c.name)]));
    }
    let sub = Schematic::load(&path)
        .map_err(|e| BuildError::Unsupported(vec![format!("{} ({e})", c.name)]))?;
    let sdir = path.parent().map(|d| d.to_path_buf());
    let conn = Connectivity::build(&sub, sdir.as_deref());
    let names = node_names(&sub, &conn)?;
    // ports ordered by their number
    let mut ports: Vec<(i64, usize)> = sub
        .components
        .iter()
        .enumerate()
        .filter(|(_, k)| k.typ == "Port")
        .map(|(i, k)| (k.props.first().and_then(|p| p.value.trim().parse().ok()).unwrap_or(0), i))
        .collect();
    ports.sort();
    let pin_net = |ci: usize, k: usize| conn.pins.iter().find(|p| p.comp == ci && p.pin == k).map(|p| p.net);
    let port_nodes: Vec<String> = ports.iter().map(|&(_, ci)| pin_net(ci, 0).map(|n| names[n].clone()).unwrap_or_else(|| "0".into())).collect();
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "sub".into());
    let base = format!("Sub_{}", stem.replace(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_', "_"));
    let mut body = String::new();
    cx.depth += 1;
    {
        let sd = sdir.clone();
        let mut inner = Ctx { dir: sd.as_deref(), depth: cx.depth, subckts: std::mem::take(&mut cx.subckts), library_models: std::mem::take(&mut cx.library_models), osdi_models: std::mem::take(&mut cx.osdi_models), unsupported: std::mem::take(&mut cx.unsupported), needs_coax: false };
        let node = |ci: usize, k: usize| pin_net(ci, k).map(|n| names[n].clone()).unwrap_or_else(|| format!("_nc_{ci}_{k}"));
        components(&sub, &node, &mut inner, &mut body)?;
        cx.subckts = inner.subckts;
        cx.library_models = inner.library_models;
        cx.osdi_models = inner.osdi_models;
        cx.unsupported = inner.unsupported;
        cx.needs_coax |= inner.needs_coax;
    }
    cx.depth -= 1;
    // ngspice resolves subcircuit names case-insensitively across the netlist.
    // Allocate after the nested definitions have claimed their names.
    let mut sub_name = base.clone();
    let mut suffix = 2;
    while cx.subckts.iter().any(|(_, used, _)| used.eq_ignore_ascii_case(&sub_name)) {
        sub_name = format!("{base}_{suffix}");
        suffix += 1;
    }
    let mut text = format!(".SUBCKT {sub_name} {}\n", port_nodes.join(" "));
    write_parameters(&sub, &mut text);
    crate::equations::Equations::parse(&sub).map_err(|e| BuildError::Unsupported(vec![e]))?.write_params(&mut text);
    let _ = writeln!(text, "{body}.ENDS");
    cx.subckts.push((path, sub_name.clone(), text));
    Ok((sub_name, ports.len()))
}

struct Sweep {
    parameter: String,
    target: String,
    restore: Option<String>,
    values: Vec<f64>,
}

fn build_sweep(sch: &Schematic, c: &Component) -> Result<Sweep, String> {
    let raw = prop(c, "Param");
    let param = raw.trim();
    let control_name = |name: &str| !name.is_empty() && name.bytes().all(|ch| ch.is_ascii_alphanumeric() || ch == b'_');
    if !control_name(param) {
        return Err(format!("unsupported sweep parameter '{param}'"));
    }
    let (target, restore) = if let Some(part) = sch.components.iter().find(|p| p.name.eq_ignore_ascii_case(param)) {
        let device = component_refdes(&part.typ, &part.name).filter(|_| {
            is_active(part) && matches!(part.typ.as_str(), "R" | "L" | "C")
        }).ok_or_else(|| format!("cannot sweep component '{param}'"))?;
        (device, None)
    } else {
        let nominal = sch.components.iter().filter(|p| matches!(p.typ.as_str(), "SpicePar" | "Eqn") && is_active(p))
            .flat_map(|p| &p.props)
            .filter_map(|p| p.value.split_once('='))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case(param))
            .map(|(_, value)| value.trim())
            .filter(|value| !value.contains(char::is_whitespace) && normalized_sweep_value(value).is_some())
            .ok_or_else(|| format!("'{param}' is not a numeric .PARAM defined in this schematic"))?;
        (param.to_string(), Some(nominal.to_string()))
    };
    let kind = prop(c, "Type");
    let points = prop(c, "Points");
    let values = match kind.as_str() {
        "lin" | "log" => {
            let count = points.trim().parse::<usize>().ok().filter(|n| (1..=1000).contains(n))
                .ok_or("built-in sweeps require between 1 and 1000 points")?;
            let start = normalized_sweep_value(&prop(c, "Start")).ok_or("invalid sweep start value")?;
            let stop = normalized_sweep_value(&prop(c, "Stop")).ok_or("invalid sweep stop value")?;
            let (lo, hi) = (start.min(stop), start.max(stop));
            if kind == "log" && lo <= 0.0 {
                return Err("logarithmic sweep bounds must be positive".into());
            }
            let divisor = (count - 1).max(1) as f64;
            (0..count).map(|i| {
                if i == 0 {
                    return lo;
                }
                if i + 1 == count {
                    return hi;
                }
                let t = i as f64 / divisor;
                if kind == "log" { (lo.ln() * (1.0 - t) + hi.ln() * t).exp() } else { lo * (1.0 - t) + hi * t }
            }).collect()
        }
        "list" | "const" => {
            let values = points.trim().strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                .unwrap_or(points.trim());
            let values = values.split(';').map(normalized_sweep_value).collect::<Option<Vec<_>>>()
                .ok_or("invalid sweep value list")?;
            if values.len() > 1000 {
                return Err("built-in sweeps support up to 1000 values".into());
            }
            values
        }
        _ => return Err(format!("unsupported sweep type '{kind}'")),
    };
    Ok(Sweep { parameter: param.to_ascii_lowercase(), target, restore, values })
}

fn build_sweep_chains(sch: &Schematic) -> Result<HashMap<String, Vec<Sweep>>, String> {
    let mut links = HashMap::new();
    let mut names = BTreeSet::new();
    for component in sch.components.iter().filter(|c| c.typ == ".SW" && is_active(c)) {
        let name = component.name.to_lowercase();
        let target = prop(component, "Sim").trim().to_lowercase();
        let sweep = build_sweep(sch, component).map_err(|error| format!("{} ({error})", component.name))?;
        if !names.insert(name.clone()) || links.insert(target.clone(), (name, sweep)).is_some() {
            return Err(format!("ambiguous sweep chain at {}", component.name));
        }
    }
    let mut chains = HashMap::new();
    for sim in sch.components.iter().filter(|c| is_active(c) && matches!(c.typ.as_str(), ".AC" | ".TR")) {
        let start = sim.name.to_lowercase();
        let mut next = start.clone();
        let mut chain = Vec::new();
        let mut size = 1usize;
        let mut targets = BTreeSet::new();
        while let Some((name, sweep)) = links.remove(&next) {
            if !targets.insert(sweep.target.to_ascii_lowercase()) {
                return Err(format!("{} sweeps '{}' more than once", sim.name, sweep.parameter));
            }
            size = size.saturating_mul(sweep.values.len());
            if size > 1000 {
                return Err(format!("{} exceeds 1000 sweep combinations", sim.name));
            }
            chain.push(sweep);
            next = name;
        }
        if !chain.is_empty() {
            chain.reverse(); // A sweep referencing another sweep is the outer loop.
            chains.insert(start, chain);
        }
    }
    if !links.is_empty() {
        return Err("every active .SW must lead to AC or TR through a non-cyclic, unambiguous chain".into());
    }
    Ok(chains)
}

fn write_sweep_start(out: &mut String, sweeps: &[Sweep], name: &str) {
    let params = sweeps.iter().map(|s| s.parameter.as_str()).collect::<Vec<_>>().join(" ");
    let _ = writeln!(out, "echo STEP {params} > spice4qucs.{name}.cir.res\nset appendwrite");
    for (i, sweep) in sweeps.iter().enumerate() {
        let values = sweep.values.iter().map(|value| value.to_string()).collect::<Vec<_>>().join(" ");
        let _ = writeln!(out, "foreach qucs_step_{i} {values}");
    }
    for (i, sweep) in sweeps.iter().enumerate().filter(|(_, s)| s.restore.is_some()) {
        let _ = writeln!(out, "alterparam {} = $qucs_step_{i}", sweep.target);
    }
    // Reload the combined .PARAM values before changing devices: reset discards
    // device alterations, including an alteration made by an outer sweep.
    if sweeps.iter().any(|s| s.restore.is_some()) {
        out.push_str("reset\n");
    }
    for (i, sweep) in sweeps.iter().enumerate().filter(|(_, s)| s.restore.is_none()) {
        let _ = writeln!(out, "alter {} = $qucs_step_{i}", sweep.target);
    }
}

fn write_sweep_end(out: &mut String, sweeps: &[Sweep], name: &str) {
    let values = (0..sweeps.len()).map(|i| format!("$qucs_step_{i}")).collect::<Vec<_>>().join(" ");
    let _ = writeln!(out, "echo 0 {values} >> spice4qucs.{name}.cir.res\ndestroy all");
    for _ in sweeps {
        out.push_str("end\n");
    }
    out.push_str("unset appendwrite\n");
    for sweep in sweeps {
        if let Some(nominal) = &sweep.restore {
            let _ = writeln!(out, "alterparam {} = {nominal}", sweep.target);
        }
    }
    out.push_str("reset\n\n");
}

fn normalized_sweep_value(value: &str) -> Option<f64> {
    crate::rftools::parse_value(value).filter(|n| n.is_finite())
}

fn noise_command(c: &Component, sch: &Schematic, conn: &Connectivity, names: &[String]) -> Result<String, String> {
    let output = prop(c, "Output");
    let output = output.trim();
    let nodes = output.get(2..).and_then(|rest| rest.strip_suffix(')'))
        .filter(|_| output.get(..2).is_some_and(|prefix| prefix.eq_ignore_ascii_case("v(")))
        .ok_or("noise output must be v(node) or v(node, reference)")?;
    let resolve = |node: &str| {
        let node = node.trim();
        if node == "0" || node.eq_ignore_ascii_case("gnd") {
            return Ok("0".to_string());
        }
        if let Some(index) = conn.net_by_name(node).or_else(|| names.iter().position(|name| name.eq_ignore_ascii_case(node))) {
            return Ok(names[index].clone());
        }
        sch.components.iter().find(|p| p.typ == "VProbe" && is_active(p) && p.name.eq_ignore_ascii_case(node))
            .map(|p| p.name.clone()).ok_or_else(|| format!("no noise output node '{node}'"))
    };
    let output = if let Some((pos, neg)) = nodes.split_once(',') {
        format!("v({},{})", resolve(pos)?, resolve(neg)?)
    } else {
        format!("v({})", resolve(nodes)?)
    };
    let source = prop(c, "Source");
    let source = source.trim();
    if source.is_empty() || source.chars().any(char::is_whitespace) {
        return Err("noise source must be an independent voltage or current source name".into());
    }
    let source = sch.components.iter().find(|p| p.name.eq_ignore_ascii_case(source) && is_active(p))
        .and_then(|p| component_refdes(&p.typ, &p.name)).unwrap_or_else(|| source.to_string());
    let start = prop(c, "Start");
    let stop = prop(c, "Stop");
    let count = prop(c, "Points").trim().parse::<u32>().ok().filter(|&n| n >= 2).ok_or("noise analysis requires at least two points")?;
    let (low, high) = normalized_sweep_value(&start).zip(normalized_sweep_value(&stop))
        .filter(|(a, b)| *a > 0.0 && *a < *b).ok_or("noise frequencies must satisfy 0 < Start < Stop")?;
    let kind = prop(c, "Type");
    let (kind, points) = match kind.as_str() {
        "lin" | "oct" | "dec" => (kind.as_str(), count.to_string()),
        "log" => ("dec", gnum(((count - 1) as f64 / (high.log10() - low.log10()).ceil().max(1.0)).ceil())),
        _ => return Err(format!("unsupported noise sweep type '{kind}'")),
    };
    let summary = prop(c, "PtsPerSummary");
    let summary = summary.trim();
    if !summary.is_empty() && summary.parse::<u32>().is_err() {
        return Err("PtsPerSummary must be an integer".into());
    }
    Ok(format!("noise {output} {source} {kind} {points} {} {} {summary}", normalize_value(&start), normalize_value(&stop)))
}

fn sp_command(c: &Component) -> Result<String, String> {
    let start = normalized_sweep_value(&prop(c, "Start")).filter(|&f| f > 0.0)
        .ok_or("start frequency must be positive")?;
    let stop = normalized_sweep_value(&prop(c, "Stop")).filter(|&f| f >= start)
        .ok_or("stop frequency must be at least the start frequency")?;
    let points = prop(c, "Points").trim().parse::<u32>().ok().filter(|&n| n > 0)
        .ok_or("the number of points must be a positive integer")?;
    match prop(c, "Type").as_str() {
        "lin" => Ok(format!("sp lin {points} {start} {stop}")),
        "log" => {
            let decades = (stop.log10() - start.log10()).ceil().max(1.0);
            let per_decade = ((points - 1) as f64 / decades).ceil().max(1.0);
            Ok(format!("sp dec {per_decade} {start} {stop}"))
        }
        _ => Err("built-in S-parameter analysis supports lin or log".into()),
    }
}

fn add_coax_dc_references(sch: &Schematic, conn: &Connectivity, names: &[String], deck: &mut String) {
    let mut used: BTreeSet<_> = deck.lines().filter_map(|line| line.split_whitespace().next())
        .map(str::to_ascii_lowercase).collect();
    let mut number = 0;
    for (net, name) in conn.nets.iter().zip(names).filter(|(_, name)| name.as_str() != "0") {
        let mut parts = net.pins.iter().map(|&pi| conn.pins[pi].comp).filter(|&ci| is_active(&sch.components[ci]));
        let Some(first) = parts.next() else { continue };
        let mut distinct = false;
        if sch.components[first].typ != "C" || !parts.all(|ci| {
            distinct |= ci != first;
            sch.components[ci].typ == "C"
        }) || !distinct {
            continue;
        }
        // The LTRA cable needs a DC operating point for AC/SP. Give each
        // capacitor-only junction a weak reference without shunting other nets.
        loop {
            number += 1;
            let id = format!("r_qucs_rs_dc_ref_{number}");
            if used.insert(id.clone()) {
                let _ = writeln!(deck, "* DC reference for capacitor-only junction\n{id} {name} 0 1e12");
                break;
            }
        }
    }
}

/// Build the netlist; `Err` lists what the built-in netlister cannot translate.
pub fn build(sch: &Schematic, conn: &Connectivity, title: &str, dir: Option<&Path>, mode: Mode) -> Result<Netlist, BuildError> {
    let names = node_names(sch, conn)?;
    let mut cx = Ctx { dir, depth: 0, subckts: Vec::new(), library_models: HashMap::new(), osdi_models: BTreeSet::new(), unsupported: BTreeSet::new(), needs_coax: false };
    let mut comps = String::new();
    let pin_node: HashMap<(usize, usize), usize> = conn.pins.iter().map(|p| ((p.comp, p.pin), p.net)).collect();
    let node = |ci: usize, k: usize| pin_node.get(&(ci, k)).map(|&n| names[n].clone()).unwrap_or_else(|| format!("_nc_{ci}_{k}"));
    components(sch, &node, &mut cx, &mut comps)?;

    fn active_of<'s>(sch: &'s Schematic, t: &'s str) -> impl Iterator<Item = &'s Component> + 's {
        sch.components.iter().filter(move |c| c.typ == t && is_active(c))
    }
    let active = |t: &'static str| active_of(sch, t);
    let mut sweeps = HashMap::new();
    let mut sp_vectors = Vec::new();
    if mode == Mode::Simulations {
        for c in sch.components.iter().filter(|c| c.typ.starts_with('.') && is_active(c)) {
            if !SUPPORTED_SIMS.contains(&c.typ.as_str()) && c.typ != ".SW" {
                cx.unsupported.insert(format!("{} simulation", c.typ));
            }
        }
        for c in active(".AC") {
            let ty = prop(c, "Type");
            if ty != "log" && ty != "lin" {
                cx.unsupported.insert(format!(".AC type '{ty}'"));
            }
        }
        for c in active(".TR") {
            if prop(c, "Type") != "lin" {
                cx.unsupported.insert(format!(".TR type '{}'", prop(c, "Type")));
            }
        }
        if active(".SP").next().is_some() {
            let ports: Vec<_> = active("Pac").collect();
            let numbers: BTreeSet<_> = ports.iter().filter_map(|p| prop(p, "Num").trim().parse::<usize>().ok()).collect();
            if ports.is_empty() || !numbers.iter().copied().eq(1..=ports.len()) {
                return Err(BuildError::Invalid("S-parameter analysis requires active Pac ports numbered consecutively from 1".into()));
            }
            for c in active(".SP") {
                if prop(c, "Noise") == "yes" || !matches!(prop(c, "Type").as_str(), "lin" | "log") {
                    cx.unsupported.insert(format!("{} (built-in S-parameter analysis supports lin/log without noise parameters)", c.name));
                }
            }
            for prefix in ["s", "y", "z"] {
                for i in 1..=ports.len() {
                    for j in 1..=ports.len() {
                        sp_vectors.push(format!("{prefix}_{i}_{j}"));
                    }
                }
            }
        }
        match build_sweep_chains(sch) {
            Ok(chains) => sweeps = chains,
            Err(error) => { cx.unsupported.insert(error); }
        }
    }
    let equations = match crate::equations::Equations::parse(sch) {
        Ok(eq) => eq,
        Err(error) => {
            cx.unsupported.insert(error);
            crate::equations::Equations::default()
        }
    };
    if !cx.unsupported.is_empty() {
        return Err(BuildError::Unsupported(cx.unsupported.into_iter().collect()));
    }
    if mode == Mode::Simulations && cx.needs_coax && (active(".AC").next().is_some() || active(".SP").next().is_some()) {
        add_coax_dc_references(sch, conn, &names, &mut comps);
    }

    let mut s = String::new();
    let _ = writeln!(s, "* qucs-s-rs {}  {title}", env!("CARGO_PKG_VERSION"));
    s.push_str(".func limexp(x) {x<80.0?exp(x):exp(80)*(x-80)}\n.func step(x) {u(x)}\n.func stp(x)  {u(x)}\n");
    write_parameters(sch, &mut s);
    equations.write_params(&mut s);
    if cx.needs_coax {
        s.push_str(include_str!("../data/coax.cir"));
        s.push('\n');
    }
    let mut models: Vec<_> = cx.library_models.values().collect();
    models.sort_by(|a, b| a.0.cmp(&b.0));
    for (_, model) in models {
        s.push_str(model);
    }
    for (_, _, text) in &cx.subckts {
        s.push_str(text);
    }
    s.push_str(&comps);
    s.push_str("\n.control\n\n");
    for path in &cx.osdi_models {
        let name = path.to_str().filter(|s| !s.contains(['\'', '\r', '\n']))
            .ok_or_else(|| BuildError::Invalid(format!("cannot quote OSDI path {}", path.display())))?
            .replace(std::path::MAIN_SEPARATOR, "/");
        let _ = writeln!(s, "pre_osdi '{name}'");
    }

    if mode == Mode::OperatingPoint {
        let _ = write!(s, "op\nprint all > {OP_OUTPUT}\ndestroy all\nreset\n\nexit\n.endc\n.END\n");
        return Ok(Netlist { text: s, node_names: names });
    }

    // output variables: labelled nets attached to an active component, probes
    let mut vars: BTreeSet<String> = BTreeSet::new();
    for (ni, net) in conn.nets.iter().enumerate() {
        if !net.named || net.name.eq_ignore_ascii_case("gnd") {
            continue;
        }
        if net.pins.iter().any(|&p| is_active(&sch.components[conn.pins[p].comp])) {
            vars.insert(names[ni].clone());
        }
    }
    let mut nods: Vec<String> = vars.iter().map(|v| format!("v({v})")).collect();
    for c in sch.components.iter().filter(|c| is_active(c)) {
        match c.typ.as_str() {
            "IProbe" => nods.push(format!("i(V{})", c.name)),
            "VProbe" => nods.push(format!("v({})", c.name)),
            _ => {}
        }
    }
    // document order, like Qucs-S
    for c in sch.components.iter().filter(|c| SUPPORTED_SIMS.contains(&c.typ.as_str()) && is_active(c)) {
        let sim_name = c.name.to_lowercase();
        let output_name = sim_name.replace(' ', "_");
        let sweep = sweeps.get(&sim_name);
        if let Some(chain) = sweep {
            write_sweep_start(&mut s, chain, &output_name);
        }
        match c.typ.as_str() {
            ".AC" => {
                let (f1, f2) = (num(&prop(c, "Start")), num(&prop(c, "Stop")));
                let np = num(&prop(c, "Points"));
                let head = if prop(c, "Type") == "log" {
                    let nd = (f2 / f1).log10().ceil().max(1.0);
                    format!("DEC {}", gnum(((np - 1.0) / nd).ceil().max(1.0)))
                } else {
                    format!("LIN {}", prop(c, "Points").trim())
                };
                let _ = writeln!(s, "{}", format!("ac {head} {} {} ", normalize_value(&prop(c, "Start")), normalize_value(&prop(c, "Stop"))).to_lowercase());
            }
            ".TR" => {
                let (t0, t1) = (num(&prop(c, "Start")), num(&prop(c, "Stop")));
                let np = num(&prop(c, "Points")).max(2.0);
                let step = (t1 - t0) / (np - 1.0);
                let mut l = format!("tran {} {} {} ", gnum(step), gnum(t1), gnum(t0));
                let ms = normalize_value(&prop(c, "MaxStep"));
                if !ms.is_empty() && ms != "0" {
                    l.push_str(&ms);
                }
                let _ = writeln!(s, "{l}");
            }
            ".DC" => s.push_str("op\n"),
            ".SP" => {
                let command = sp_command(c).map_err(|error| BuildError::Invalid(format!("{}: {error}", c.name)))?;
                let _ = writeln!(s, "{command}");
            }
            ".NOISE" => {
                let command = noise_command(c, sch, conn, &names)
                    .map_err(|error| BuildError::Invalid(format!("{}: {error}", c.name)))?;
                let _ = writeln!(s, "{command}\nprint inoise_total onoise_total > spice4qucs.{output_name}.cir.noise\nsetplot previous");
            }
            _ => {}
        }
        let sweep_values = sweep.into_iter().flatten().enumerate()
            .filter(|(_, step)| step.restore.is_some())
            .map(|(i, step)| (step.parameter.clone(), format!("$qucs_step_{i}")))
            .collect();
        let mut dep = equations.write_results(&mut s, &c.typ, &sweep_values);
        for e in active("NutmegEq") {
            let used = prop_at(e, 0).to_lowercase();
            let numbered = used.chars().next().map(|ch| ch.is_alphabetic()).unwrap_or(false) && used.chars().last().map(|ch| ch.is_ascii_digit()).unwrap_or(false);
            let matches = if numbered { sim_name == used } else { sim_name.starts_with(&used) };
            if matches || used == "all" {
                for p in e.props.iter().skip(1) {
                    if let Some((k, v)) = p.value.split_once('=') {
                        let _ = writeln!(s, "let {} = {}", k.trim(), v.trim());
                        dep.push(k.trim().to_string());
                    }
                }
            }
        }
        let mut all = if c.typ == ".SP" { sp_vectors.clone() } else { nods.clone() };
        all.extend(dep);
        if c.typ == ".DC" {
            let _ = writeln!(s, "print {} > spice4qucs.{sim_name}.ngspice.dc.print", all.join(" "));
        } else if c.typ == ".NOISE" {
            let _ = writeln!(s, "write spice4qucs.{output_name}.raw all");
        } else if !all.is_empty() {
            let _ = writeln!(s, "write spice4qucs.{output_name}.plot {}", all.join(" "));
        }
        if let Some(chain) = sweep {
            write_sweep_end(&mut s, chain, &output_name);
        } else {
            s.push_str("destroy all\nreset\n\n");
        }
    }
    s.push_str("exit\n.endc\n.END\n");
    Ok(Netlist { text: s, node_names: names })
}

/// Netlist a schematic file with the built-in netlister.
pub fn build_file(sch_path: &Path, mode: Mode) -> Result<(Netlist, Connectivity), BuildError> {
    let sch = Schematic::load(sch_path).map_err(|e| BuildError::Unsupported(vec![e]))?;
    let dir = sch_path.parent();
    let conn = Connectivity::build(&sch, dir);
    let title = sch_path.display().to_string().replace('\\', "/");
    let n = build(&sch, &conn, &title, dir, mode)?;
    Ok((n, conn))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_values_keep_their_si_prefix() {
        assert_eq!(normalize_value("1 MV"), "1MEG");
        assert_eq!(normalize_value("-1 MV"), "-1MEG");
        assert_eq!(normalize_value("+1 MV"), "+1MEG");
        assert_eq!(normalize_value("-.5 MHz"), "-.5MEG");
        assert_eq!(normalize_value("-20 dBm"), "-20");
    }

    #[test]
    fn voltage_probe_cannot_reuse_a_circuit_node() {
        let mut sch = Schematic::new_empty("probe");
        sch.components.push(crate::library::new_component("VProbe", "Meter", 0, 0).unwrap());
        let mut wire = crate::schematic::Wire::new(0, 100, 100, 100);
        wire.label = "meter".into();
        sch.wires.push(wire);
        let conn = Connectivity::build(&sch, None);
        let Err(BuildError::Invalid(error)) = build(&sch, &conn, "probe", None, Mode::OperatingPoint) else {
            panic!("expected voltage probe collision");
        };
        assert!(error.contains("voltage probe 'Meter' and net 'meter'"));
    }

    #[test]
    fn distinct_nets_cannot_share_a_spice_node_name() {
        for (left, right) in [("OUT", "out"), ("supply rail", "supply_rail")] {
            let mut sch = Schematic::new_empty("nets");
            for (x, label) in [(0, left), (100, right)] {
                let mut wire = crate::schematic::Wire::new(x, 0, x + 50, 0);
                wire.label = label.into();
                sch.wires.push(wire);
            }
            let conn = Connectivity::build(&sch, None);
            assert_eq!(conn.nets.len(), 2);
            let Err(BuildError::Invalid(error)) = node_names(&sch, &conn) else {
                panic!("expected node name collision");
            };
            assert!(error.contains(left) && error.contains(right), "{error}");
        }
    }

    #[test]
    fn generated_node_names_skip_user_labels() {
        let mut sch = Schematic::new_empty("nets");
        sch.wires.push(crate::schematic::Wire::new(0, 0, 50, 0));
        let mut labelled = crate::schematic::Wire::new(100, 0, 150, 0);
        labelled.label = "_NET1".into();
        sch.wires.push(labelled);
        let conn = Connectivity::build(&sch, None);
        assert_eq!(node_names(&sch, &conn).unwrap(), vec!["_net2", "_NET1"]);
    }

    #[test]
    fn refdes_preserves_unicode_and_rejects_colliding_legacy_names() {
        assert_eq!(component_refdes("R", "抵抗").as_deref(), Some("R抵抗"));
        for duplicate in ["r1", "1"] {
            let mut sch = Schematic::new_empty("names");
            for name in ["R1", duplicate] {
                sch.components.push(crate::library::new_component("R", name, 0, 0).unwrap());
            }
            let conn = Connectivity::build(&sch, None);
            let Err(BuildError::Invalid(message)) = build(&sch, &conn, "names", None, Mode::Simulations) else {
                panic!("expected duplicate SPICE name for {duplicate}");
            };
            assert!(message.contains("duplicate SPICE element"));
        }
    }

    #[test]
    fn subcircuits_with_colliding_file_stems_receive_distinct_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent = Schematic::new_empty("parent");
        for (i, file) in ["a/cell.sch", "b/CELL.sch", "a/cell.sch"].iter().enumerate() {
            let path = dir.path().join(file);
            Schematic::new_empty("cell").save(&path).unwrap();
            let mut c = crate::library::new_component("Sub", &format!("S{i}"), 0, 0).unwrap();
            c.props[0].value = file.to_string();
            parent.components.push(c);
        }
        let conn = Connectivity::build(&parent, Some(dir.path()));
        let net = build(&parent, &conn, "parent", Some(dir.path()), Mode::Simulations).unwrap();
        assert_eq!(net.text.lines().filter(|line| line.starts_with(".SUBCKT")).count(), 2);
        assert!(net.text.lines().any(|line| line == "XS0 Sub_cell"));
        assert!(net.text.lines().any(|line| line == "XS1 Sub_CELL_2"));
        assert!(net.text.lines().any(|line| line == "XS2 Sub_cell"));
    }

    #[test]
    fn values_like_qucs_s() {
        assert_eq!(normalize_value("10k"), "10K");
        assert_eq!(normalize_value("50 Ohm"), "50");
        assert_eq!(normalize_value("1 GOhm"), "1G");
        assert_eq!(normalize_value("1 MOhm"), "1MEG");
        assert_eq!(normalize_value("1.5 nF"), "1.5N");
        assert_eq!(normalize_value("1500 nH"), "1500N");
        assert_eq!(normalize_value("13.56 MHz"), "13.56MEG");
        assert_eq!(normalize_value("1 kHz"), "1K");
        assert_eq!(normalize_value("6.76915 mA"), "6.76915M");
        assert_eq!(normalize_value("20 us"), "20U");
        assert_eq!(normalize_value("15 V"), "15");
        assert_eq!(normalize_value("Rload"), "{RLOAD}");
        assert_eq!(normalize_value("1e6"), "1E6");
        assert_eq!(normalize_value("'a*2'"), "'a*2'");
    }

    #[test]
    fn g_format() {
        assert_eq!(gnum(5e-6), "5e-06");
        assert_eq!(gnum(0.003), "0.003");
        assert_eq!(gnum(5e-10), "5e-10");
        assert_eq!(gnum(2e-5), "2e-05");
        assert_eq!(gnum(50.0), "50");
        assert_eq!(gnum(0.0), "0");
        assert_eq!(gnum(123456.0), "123456");
        assert_eq!(gnum(1234567.0), "1.23457e+06");
    }

    fn lines_of(path: &str) -> Vec<String> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
        let (n, _) = build_file(&p, Mode::Simulations).expect("netlist");
        n.text.lines().skip(4).map(|l| l.to_string()).collect()
    }

    #[test]
    fn inverting_amp_matches_qucs_s() {
        let l = lines_of("examples/inverting_amp.sch");
        let has = |s: &str| l.iter().any(|x| x.trim_end() == s.trim_end());
        assert!(has("V1 in 0 DC 0 SIN(0 1 1K 0 0 0) AC 1 ACPHASE 0"), "{l:#?}");
        assert!(has("RL out 0  2K tc1=0.0 tc2=0.0"), "{l:#?}");
        assert!(l.iter().any(|x| x.starts_with("B_OP1 out 0 V = 1E6*V(0,")), "{l:#?}");
        assert!(has("ac dec 50 10 10meg"), "{l:#?}");
        assert!(has("let gain_db = dB(v(out)/v(in))"), "{l:#?}");
        assert!(has("write spice4qucs.ac1.plot v(in) v(out) gain_db"), "{l:#?}");
        assert!(has("tran 5e-06 0.003 0"), "{l:#?}");
        assert!(has("write spice4qucs.tr1.plot v(in) v(out)"), "{l:#?}");
    }

    #[test]
    fn plasma_example_matches_qucs_s() {
        let l = lines_of("examples/arxiv1902_02074_rf_plasma.sch");
        let has = |s: &str| l.iter().any(|x| x.trim_end() == s.trim_end());
        assert!(l.iter().any(|x| x.ends_with("0 DC 0 SIN(0 100 13.56MEG 0 0 0) AC 100 ACPHASE 0")), "{l:#?}");
        assert!(has("Cm1 0 tl  1550P"), "{l:#?}");
        assert!(has("BIe1 e1  p1   I = 2.91495*exp(min(-(V(p1)-V(e1))/4.73,30))") || l.iter().any(|x| x.starts_with("BIe1 e1  p1 ")), "{l:#?}");
        assert!(has("Ii1 p1 e1 DC 6.76915M"), "{l:#?}");
        assert!(has("Bq1 q1  0   I = i(Vam1)") || l.iter().any(|x| x.starts_with("Bq1 q1  0 ")), "{l:#?}");
        assert!(has("tran 5e-10 2e-05 0"), "{l:#?}");
        assert!(has("write spice4qucs.tr1.plot v(e1) v(p1) v(p2) v(q1) v(q2) v(tl) v(vl)"), "{l:#?}");
    }

    #[test]
    fn op_mode_prints_everything() {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/inverting_amp.sch");
        let (n, conn) = build_file(&p, Mode::OperatingPoint).unwrap();
        assert!(n.text.contains(&format!("print all > {OP_OUTPUT}")));
        assert!(!n.text.contains("tran "));
        assert_eq!(n.node_names.len(), conn.nets.len());
        assert!(n.node_names.iter().any(|x| x == "0"));
    }

    #[test]
    fn supported_types_exist() {
        for t in SUPPORTED_COMPONENTS.iter().chain(SUPPORTED_SIMS.iter()) {
            assert!(lib().info(t).is_some(), "{t}");
            assert!(is_supported(t));
        }
        assert!(!is_supported(".HB"));
    }

    #[test]
    fn coax_uses_one_embedded_model_with_each_instances_parameters() {
        let mut sch = Schematic::new_empty("coax");
        sch.version = "26.2.0".into();
        let mut line = crate::library::new_component("COAX", "Line1", 0, 0).unwrap();
        line.props[5].value = "500 mm".into();
        let other = crate::library::new_component("COAX", "Line2", 300, 0).unwrap();
        sch.components.extend([line, other]);
        let conn = Connectivity::build(&sch, None);
        let net = build(&sch, &conn, "coax", None, Mode::OperatingPoint).unwrap().text;
        assert_eq!(net.matches(".SUBCKT qucs_rs_coax ").count(), 1);
        for (name, length) in [("XLine1", "500MM"), ("XLine2", "1500MM")] {
            let instance = net.lines().find(|line| line.starts_with(name)).unwrap();
            let words: Vec<_> = instance.split_whitespace().collect();
            assert_eq!((words[2], words[4], words[5]), ("0", "0", "qucs_rs_coax"));
            assert!(instance.contains(&format!(" L={length} ")), "{instance}");
        }
    }

    #[test]
    fn unsupported_is_reported() {
        let mut sch = Schematic::new_empty("t");
        let mut eqn = crate::library::new_component("Eqn", "Eqn1", 0, 0).unwrap();
        eqn.props.truncate(1);
        eqn.props[0].value = "spec=S[2,1]".into();
        sch.components.push(eqn);
        sch.components.push(crate::library::new_component(".HB", "HB1", 0, 100).unwrap());
        let conn = Connectivity::build(&sch, None);
        let Err(BuildError::Unsupported(e)) = build(&sch, &conn, "t", None, Mode::Simulations) else {
            panic!("expected unsupported components and analyses");
        };
        assert!(e.iter().any(|x| x.contains("Eqn")), "{e:?}");
        assert!(e.iter().any(|x| x.contains(".HB")), "{e:?}");
    }
}
