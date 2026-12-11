//! Simulation: Qucs-S generates the ngspice netlist (`qucs-s -n --ngspice`),
//! ngspice runs in batch mode and the raw / print outputs are parsed.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
const NO_WINDOW: u32 = 0x0800_0000;

const QUCS_NETLIST_TIMEOUT: Duration = Duration::from_secs(30);

struct SimulationDeadline {
    started: Instant,
    timeout: Duration,
}

impl SimulationDeadline {
    fn new(timeout_s: u64) -> Self {
        Self { started: Instant::now(), timeout: Duration::from_secs(timeout_s) }
    }

    fn remaining(&self, stage: &str) -> Result<Duration, String> {
        let remaining = self.timeout.saturating_sub(self.started.elapsed());
        if remaining.is_zero() {
            return Err(format!("simulation timed out after {} s while {stage}", self.timeout.as_secs()));
        }
        Ok(remaining)
    }
}

fn first_existing(c: &[Option<PathBuf>]) -> Option<PathBuf> {
    c.iter().flatten().find(|p| p.is_file()).cloned()
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for ext in ["", ".exe"] {
            let p = dir.join(format!("{name}{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

pub fn qucs_s_path() -> Result<PathBuf, String> {
    first_existing(&[
        std::env::var_os("QUCS_S_PATH").map(PathBuf::from),
        which("qucs-s"),
        Some(PathBuf::from(r"C:\Program Files\Qucs-S\bin\qucs-s.exe")),
        Some(PathBuf::from(r"C:\Program Files (x86)\Qucs-S\bin\qucs-s.exe")),
        Some(PathBuf::from("/usr/bin/qucs-s")),
        Some(PathBuf::from("/usr/local/bin/qucs-s")),
        Some(PathBuf::from("/Applications/qucs-s.app/Contents/MacOS/qucs-s")),
    ])
    .ok_or_else(|| "qucs-s not found (needed to generate netlists). Set QUCS_S_PATH.".to_string())
}

pub fn ngspice_path() -> Result<PathBuf, String> {
    first_existing(&[
        std::env::var_os("NGSPICE_PATH").map(PathBuf::from),
        which("ngspice_con"),
        Some(PathBuf::from(r"C:\Spice64\bin\ngspice_con.exe")),
        which("ngspice"),
    ])
    .or_else(|| {
        let q = qucs_s_path().ok()?;
        let bin = q.parent()?;
        first_existing(&[Some(bin.join("ngspice_con.exe")), Some(bin.join("ngspice"))])
    })
    .ok_or_else(|| "ngspice not found. Set NGSPICE_PATH to ngspice_con.exe / ngspice.".to_string())
}

fn cmd(p: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(p);
    #[cfg(windows)]
    c.creation_flags(NO_WINDOW);
    c.stdin(Stdio::null());
    c
}

/// Which netlister `netlist` uses: `QUCS_RS_NETLISTER` = `auto` (default: built-in,
/// qucs-s for what it cannot translate), `builtin` or `qucs-s`.
fn netlister_pref() -> String {
    std::env::var("QUCS_RS_NETLISTER").unwrap_or_default().to_ascii_lowercase()
}

/// Netlist a saved schematic: the built-in netlister, or qucs-s for parts it does not know.
pub fn netlist(sch_path: &Path, out: &Path) -> Result<String, String> {
    netlist_with_preference(sch_path, out, &netlister_pref())
}

pub fn netlist_with_preference(sch_path: &Path, out: &Path, pref: &str) -> Result<String, String> {
    netlist_with_deadline(sch_path, out, pref, None)
}

fn netlist_with_deadline(
    sch_path: &Path,
    out: &Path,
    pref: &str,
    deadline: Option<&SimulationDeadline>,
) -> Result<String, String> {
    if pref == "qucs-s" || pref == "qucs" {
        return run_qucs_netlister(&qucs_s_path()?, sch_path, out, deadline);
    }
    match crate::spice::build_file(sch_path, crate::spice::Mode::Simulations) {
        Ok((n, _)) => {
            if let Some(d) = out.parent() {
                let _ = fs::create_dir_all(d);
            }
            fs::write(out, &n.text).map_err(|e| format!("{}: {e}", out.display()))?;
            Ok(n.text)
        }
        Err(crate::spice::BuildError::Invalid(error)) => Err(error),
        Err(error) => {
            let reason = error.to_string();
            if pref == "builtin" {
                return Err(reason);
            }
            let q = qucs_s_path().map_err(|e| format!("{reason}\n{e}"))?;
            run_qucs_netlister(&q, sch_path, out, deadline).map_err(|e| format!("{reason}\n{e}"))
        }
    }
}

/// Netlist a saved schematic with qucs-s.
pub fn netlist_qucs_s(sch_path: &Path, out: &Path) -> Result<String, String> {
    run_qucs_netlister(&qucs_s_path()?, sch_path, out, None)
}

fn qucs_version_series(version: &str) -> Option<(u32, u32)> {
    let (major, rest) = version.split_once('.')?;
    let (minor, patch) = rest.split_once('.')?;
    patch.parse::<u32>().ok()?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

fn reported_qucs_version(output: &str) -> Option<&str> {
    output.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if !matches!(words.next()?, "qucs-s" | "qucs") {
            return None;
        }
        words.map(|word| word.trim_start_matches('s')).find(|word| qucs_version_series(word).is_some())
    })
}

fn probe_qucs_version(q: &Path, timeout: Duration) -> Option<String> {
    let mut output = tempfile::tempfile().ok()?;
    let mut process = cmd(q)
        .arg("--version")
        .stdout(output.try_clone().ok()?)
        .stderr(Stdio::null())
        .spawn().ok()?;
    if !wait_for_process(&mut process, "qucs-s --version", timeout).ok()?.success() {
        return None;
    }
    use std::io::{Seek, SeekFrom};
    output.seek(SeekFrom::Start(0)).ok()?;
    let mut text = String::new();
    output.take(4096).read_to_string(&mut text).ok()?;
    reported_qucs_version(&text).map(str::to_owned)
}

fn run_qucs_netlister(
    q: &Path,
    sch_path: &Path,
    out: &Path,
    deadline: Option<&SimulationDeadline>,
) -> Result<String, String> {
    let sch_path = canonical(sch_path)?;
    let probe_timeout = Duration::from_secs(3);
    let probe_timeout = match deadline {
        Some(d) => probe_timeout.min(d.remaining("checking the Qucs-S version")?),
        None => probe_timeout,
    };
    let installed = probe_qucs_version(q, probe_timeout);
    crate::spice::validate_qucs_input(&sch_path, |file, version| {
        if let Some(installed) = &installed {
            // Qucs-S compares the major and minor numbers when loading a file.
            if qucs_version_series(version) > qucs_version_series(installed) {
                return Err(format!(
                    "{} uses Qucs schematic version {version}, but {} is Qucs-S {installed}. \
                     Set QUCS_S_PATH to a Qucs-S version that supports this schematic.",
                    file.display(), q.display()
                ));
            }
        }
        Ok(())
    })?;
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("cannot create netlist output directory {}: {e}", parent.display()))?;
    // Qucs-S opens a modal dialog if it cannot open its output file. Give it a
    // writable, private directory and publish the netlist only after success.
    let staging = tempfile::Builder::new()
        .prefix(".qucs-netlist-")
        .tempdir_in(canonical(parent)?)
        .map_err(|e| format!("cannot stage netlist in {}: {e}", parent.display()))?;
    let net_path = staging.path().join("netlist.cir");
    let log_path = staging.path().join("qucs-s.log");
    // Redirect to a file so waiting for Qucs-S never depends on EOF from a
    // pipe that a descendant process may still have open.
    let log = fs::File::create(&log_path).map_err(|e| format!("cannot create Qucs-S log: {e}"))?;
    let stderr = log.try_clone().map_err(|e| format!("cannot redirect Qucs-S diagnostics: {e}"))?;
    let timeout = match deadline {
        Some(deadline) => QUCS_NETLIST_TIMEOUT.min(deadline.remaining("preparing qucs-s")?),
        None => QUCS_NETLIST_TIMEOUT,
    };
    let mut child = cmd(q)
        .args(["-n", "--ngspice", "-i"])
        .arg(&sch_path)
        .arg("-o")
        .arg(&net_path)
        .stdout(log)
        .stderr(stderr)
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", q.display()))?;
    let diagnostic = |error: String| {
        let mut bytes = Vec::new();
        if let Ok(log) = fs::File::open(&log_path) {
            let _ = log.take(64 * 1024).read_to_end(&mut bytes);
        }
        let log = String::from_utf8_lossy(&bytes);
        let message = format!("qucs-s failed to create a netlist for {}: {error}", sch_path.display());
        if log.trim().is_empty() {
            message
        } else {
            format!("{message}\n{}", log.trim())
        }
    };
    let status = wait_for_process(&mut child, "qucs-s", timeout).map_err(diagnostic)?;
    if !status.success() {
        return Err(diagnostic(status.to_string()));
    }
    let bytes = fs::read(&net_path)
        .map_err(|e| diagnostic(format!("cannot read generated netlist: {e}")))?;
    let mut net = String::from_utf8_lossy(&bytes).into_owned();
    if !net.lines().any(|line| line.trim().eq_ignore_ascii_case(".end")) {
        return Err(diagnostic("generated netlist is empty or incomplete (missing .end)".into()));
    }
    if let Some(dir) = sch_path.parent() {
        if bind_project_spice_files(&mut net, dir).map_err(diagnostic)? {
            fs::write(&net_path, &net).map_err(|e| diagnostic(format!("cannot update generated netlist: {e}")))?;
        }
    }
    fs::rename(&net_path, out).map_err(|e| format!("cannot write netlist {}: {e}", out.display()))?;
    Ok(net)
}

fn wait_for_process(child: &mut Child, name: &str, timeout: Duration) -> Result<ExitStatus, String> {
    let started = Instant::now();
    let error = loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(e) => break format!("cannot wait for {name}: {e}"),
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break format!("{name} timed out after {} s", timeout.as_secs_f64());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(20)));
    };
    if let Err(e) = child.kill() {
        return Err(format!("{error}; cannot terminate {name}: {e}"));
    }
    if let Err(e) = child.wait() {
        return Err(format!("{error}; cannot reap {name}: {e}"));
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_qucs_s_version_and_compares_release_series() {
        assert_eq!(reported_qucs_version("qucs-s qucs s26.1.1 (b88d6fe)\r\n"), Some("26.1.1"));
        assert_eq!(reported_qucs_version("qucs-s 26.2.0\n"), Some("26.2.0"));
        assert_eq!(reported_qucs_version("Qt 6.8.1\n"), None);
        assert_eq!(qucs_version_series("26.1.2"), qucs_version_series("26.1.1"));
        assert!(qucs_version_series("26.10.0") > qucs_version_series("26.2.99"));
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn timeout_terminates_and_reaps_process() {
        #[cfg(windows)]
        let mut child = cmd(Path::new("powershell.exe"))
            .args(["-NoProfile", "-NonInteractive", "-Command", "Start-Sleep -Seconds 60"])
            .spawn()
            .unwrap();
        #[cfg(unix)]
        let mut child = cmd(Path::new("sleep")).arg("60").spawn().unwrap();

        let result = wait_for_process(&mut child, "qucs-s", Duration::from_millis(100));
        assert!(result.unwrap_err().contains("timed out"));
        assert!(!child.try_wait().unwrap().unwrap().success());
    }

    #[test]
    fn reports_when_an_analysis_has_no_saved_output() {
        assert_eq!(
            simulation_outputs(".control\nreset\nexit\n.endc\n"),
            Err(NO_ANALYSIS.into())
        );
        assert_eq!(
            simulation_outputs(".CONTROL\nAC DEC 10 1 100\nexit\n.ENDC\n"),
            Err(NO_ANALYSIS_OUTPUT.into())
        );
        assert_eq!(
            simulation_outputs(".control\nop\nprint   > dc.print\nexit\n.endc\n"),
            Err(NO_ANALYSIS_OUTPUT.into())
        );
        assert_eq!(
            simulation_outputs(".control\nop\nPRINT\tv(out) >> dc.print\n.endc\n"),
            Ok(vec!["dc.print".into()])
        );
        assert_eq!(
            simulation_outputs(".control\nac dec 10 1 100\nwrite ac.plot v(out)\n.endc\n"),
            Ok(vec!["ac.plot".into()])
        );
    }

    #[test]
    fn a_busy_workspace_obeys_the_simulation_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock_workspace(dir.path(), &SimulationDeadline::new(2)).unwrap();
        let deadline = SimulationDeadline { started: Instant::now(), timeout: Duration::from_millis(100) };
        let error = lock_workspace(dir.path(), &deadline).unwrap_err();
        assert!(error.contains("waiting for the simulation workspace lock"));
        drop(held);
        assert!(lock_workspace(dir.path(), &SimulationDeadline::new(2)).is_ok());
    }

    #[test]
    fn include_tracking_reads_nested_files_relative_to_their_parent() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("model files");
        fs::create_dir(&home).unwrap();
        let first = home.join("parent.inc");
        let second = home.join("leaf.inc");
        fs::write(&first, ".inc 'leaf.inc'\n").unwrap();
        fs::write(&second, ".param gain=3\n").unwrap();
        let shadow = dir.path().join("leaf.inc");
        fs::write(&shadow, ".param gain=99\n").unwrap();
        let deadline = SimulationDeadline::new(5);
        let mut files = SpiceRunFiles::new(dir.path(), &deadline);
        let deck = files.stage_deck(".INCLUDE \"model files/parent.inc\"\n", &dir.path().join("original.cir")).unwrap();
        let rewritten = fs::read_to_string(deck).unwrap();
        let (model, _) = external_spice_file(&rewritten).unwrap();
        let copied_model = fs::read_to_string(model).unwrap();
        let (leaf, _) = external_spice_file(&copied_model).unwrap();
        assert_eq!(PathBuf::from(leaf), second);
        let sources = &files.sources;
        assert_eq!(sources.get(&first).and_then(Option::as_deref), Some(b".inc 'leaf.inc'\n".as_slice()));
        assert_eq!(sources.get(&second).and_then(Option::as_deref), Some(b".param gain=3\n".as_slice()));
        assert!(!sources.contains_key(&shadow));
    }

    #[test]
    fn library_tracking_distinguishes_file_references_from_section_declarations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("feedback models.lib");
        let contents = b".lib feedback\n.param gain=3\n.endl feedback\n";
        fs::write(&path, contents).unwrap();
        let deadline = SimulationDeadline::new(5);
        let mut files = SpiceRunFiles::new(dir.path(), &deadline);
        let original = dir.path().join("original.cir");
        let deck = files.stage_deck(".LIB 'feedback models.lib' feedback\n", &original).unwrap();
        assert_eq!(deck, original);
        let sources = &files.sources;
        assert_eq!(sources.get(&path).and_then(Option::as_deref), Some(contents.as_slice()));
        assert_eq!(sources.len(), 1);
        assert_eq!(external_spice_file(".lib feedback ; a section declaration"), None);
    }

    #[test]
    fn output_names_keep_dotted_analysis_names() {
        assert_eq!(short_name("spice4qucs.ac.a.plot", ""), "ac.a");
        assert_eq!(short_name("spice4qucs.dc.source.ngspice.dc.print", ""), "dc.source");
        assert_eq!(short_name("spice4qucs.ac1._swp.plot", ""), "ac1._swp");
        assert_eq!(
            short_name("spice4qucs.noise.input._swp_swp.raw", "echo STEP > spice4qucs.noise.input.cir.res\n"),
            "noise.input"
        );
        assert_eq!(
            sweep_metadata_path(Path::new("."), "spice4qucs.ac.a._swp.plot", "echo STEP > spice4qucs.ac.a.cir.res\n"),
            Some(Path::new(".").join("spice4qucs.ac.a.cir.res"))
        );
    }

    #[test]
    fn truncated_raw_outputs_are_rejected() {
        let header = "Title: circuit\nPlotname: AC Analysis\nFlags: real\nNo. Variables: 2\nNo. Points: 2\nVariables:\n  0 frequency frequency\n  1 v(out) voltage\n";
        let valid = format!("{header}Values:\n0 1000\n1\n1 2000\n2\n");
        let plots = parse_raw(valid.as_bytes(), "ac1").unwrap();
        assert_eq!(plots[0].vectors[1].re, vec![1.0, 2.0]);
        let truncated = format!("{header}Values:\n0 1000\n1\n1 2000\n");
        assert!(parse_raw(truncated.as_bytes(), "ac1").unwrap_err().contains("truncated"));
        let invalid = format!("{header}Values:\n0 1000\n1\n1 2000\ninvalid\n");
        assert!(parse_raw(invalid.as_bytes(), "ac1").unwrap_err().contains("invalid raw sample"));

        let mut binary = format!("{header}Binary:\n").into_bytes();
        for sample in [1000.0_f64, 1.0, 2000.0, 2.0] {
            binary.extend(sample.to_le_bytes());
        }
        assert!(parse_raw(&binary, "ac1").is_ok());
        binary.pop();
        assert!(parse_raw(&binary, "ac1").unwrap_err().contains("truncated"));
    }

    #[test]
    fn project_model_paths_are_bound_without_moving_other_operands() {
        let dir = tempfile::tempdir().unwrap();
        let include = dir.path().join("pair with spaces.inc");
        let library = dir.path().join("feedback.lib");
        fs::write(&include, "").unwrap();
        fs::write(&library, "").unwrap();
        let mut net = "  .include 'pair with spaces.inc'\n.lib feedback.lib section\n.include other.inc\n".to_string();
        assert!(bind_project_spice_files(&mut net, dir.path()).unwrap());
        let files: Vec<_> = net.lines().filter_map(external_spice_file).map(|(file, _)| Path::new(file)).collect();
        assert_eq!(files, vec![include.as_path(), library.as_path(), Path::new("other.inc")]);
        assert!(net.lines().nth(1).unwrap().ends_with(" section"));
    }

    #[test]
    fn one_point_interpolation_only_returns_the_measured_point() {
        assert_eq!(interp(&[1000.0], &[2.0], 1000.0), Some(2.0));
        assert_eq!(interp(&[1000.0], &[2.0], 1e9), None);
        assert_eq!(interp(&[1000.0, 3000.0], &[2.0, 4.0], 2000.0), Some(3.0));
        assert_eq!(interp(&[1000.0, 3000.0], &[2.0], 2000.0), None);
    }
}

#[derive(Clone, Debug)]
pub struct Vector {
    pub name: String,
    pub unit: String,
    pub re: Vec<f64>,
    pub im: Option<Vec<f64>>,
}

impl Vector {
    pub fn is_complex(&self) -> bool {
        self.im.as_ref().map(|v| v.iter().any(|x| x.abs() > 0.0)).unwrap_or(false)
    }
    pub fn mag(&self, i: usize) -> f64 {
        match &self.im {
            Some(im) => (self.re[i].powi(2) + im[i].powi(2)).sqrt(),
            None => self.re[i].abs(),
        }
    }
    pub fn phase_deg(&self, i: usize) -> f64 {
        match &self.im {
            Some(im) => im[i].atan2(self.re[i]).to_degrees(),
            None => {
                if self.re[i] < 0.0 {
                    180.0
                } else {
                    0.0
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Plot {
    pub name: String,
    pub base: String,
    pub kind: String,
    pub title: String,
    pub vectors: Vec<Vector>,
    pub sweep: Option<Value>,
}

impl Plot {
    pub fn scale(&self) -> Option<&Vector> {
        self.vectors.first().filter(|v| self.kind != "op" && !(self.kind == "noise" && v.name == "inoise_total"))
    }
    pub fn vector(&self, name: &str) -> Option<&Vector> {
        let n = name.trim().to_ascii_lowercase();
        self.vectors.iter().find(|v| v.name.to_ascii_lowercase() == n).or_else(|| {
            // v(out) <-> out
            let bare = n.trim_start_matches("v(").trim_end_matches(')').to_string();
            self.vectors.iter().find(|v| {
                let vn = v.name.to_ascii_lowercase();
                vn == bare || vn == format!("v({bare})")
            })
        })
    }
    pub fn summary(&self) -> Value {
        let mut vecs = serde_json::Map::new();
        for v in self.vectors.iter().take(80) {
            vecs.insert(v.name.clone(), describe(v));
        }
        let mut o = json!({
            "analysis": self.name,
            "kind": self.kind,
            "title": self.title,
            "points": self.vectors.first().map(|v| v.re.len()).unwrap_or(0),
            "scale": self.scale().map(|v| v.name.clone()),
            "vectors": vecs,
        });
        if let Some(s) = &self.sweep {
            o["sweep"] = s.clone();
            o["base"] = json!(self.base);
        }
        o
    }
}

fn g6(x: f64) -> Value {
    if !x.is_finite() {
        return json!(x.to_string());
    }
    let s = format!("{:.6e}", x);
    json!(s.parse::<f64>().unwrap_or(x))
}

pub fn describe(v: &Vector) -> Value {
    let n = v.re.len();
    if n == 0 {
        return json!({"n": 0});
    }
    if v.is_complex() {
        let mags: Vec<f64> = (0..n).map(|i| v.mag(i)).collect();
        let mx = mags.iter().cloned().fold(f64::MIN, f64::max);
        let mn = mags.iter().cloned().fold(f64::MAX, f64::min);
        return json!({"n": n, "unit": v.unit, "complex": true, "mag_min": g6(mn), "mag_max": g6(mx),
            "first": [g6(v.re[0]), g6(v.im.as_ref().unwrap()[0])], "last": [g6(v.re[n-1]), g6(v.im.as_ref().unwrap()[n-1])]});
    }
    if n == 1 {
        return json!({"value": g6(v.re[0]), "unit": v.unit});
    }
    let mx = v.re.iter().cloned().fold(f64::MIN, f64::max);
    let mn = v.re.iter().cloned().fold(f64::MAX, f64::min);
    let mean = v.re.iter().sum::<f64>() / n as f64;
    json!({"n": n, "unit": v.unit, "min": g6(mn), "max": g6(mx), "first": g6(v.re[0]), "last": g6(v.re[n-1]), "mean": g6(mean)})
}

fn kind_from_title(t: &str) -> &'static str {
    let t = t.to_ascii_lowercase();
    let word = |w: &str| t.split(|c: char| !c.is_alphanumeric()).any(|x| x == w);
    if t.contains("dc transfer") {
        "dc"
    } else if word("sp") || t.contains("s-parameter") {
        "sp"
    } else if word("ac") {
        "ac"
    } else if word("transient") {
        "tran"
    } else if word("operating") {
        "op"
    } else if word("noise") {
        "noise"
    } else if word("fourier") {
        "fourier"
    } else if word("distortion") {
        "disto"
    } else if t.contains("pole") {
        "pz"
    } else if word("sensitivity") {
        "sens"
    } else {
        "other"
    }
}

/// ngspice writes unit *names* ("frequency", "voltage"); show SI symbols instead.
fn si_unit(u: &str) -> String {
    match u.split_whitespace().next().unwrap_or("").to_ascii_lowercase().as_str() {
        "frequency" | "hertz" => "Hz".into(),
        "time" => "s".into(),
        "voltage" => "V".into(),
        "current" => "A".into(),
        "voltage-density" => "V/√Hz".into(),
        "current-density" => "A/√Hz".into(),
        "decibel" => "dB".into(),
        "degree" | "degrees" => "°".into(),
        "radian" | "radians" => "rad".into(),
        "impedance" => "Ω".into(),
        "admittance" => "S".into(),
        "s-param" => String::new(),
        "notype" | "" => String::new(),
        _ => u.to_string(),
    }
}

const REAL_UNITS: [&str; 8] = ["frequency", "time", "decibel", "degree", "degrees", "radian", "radians", "hertz"];

fn parse_raw(data: &[u8], name: &str) -> Result<Vec<Plot>, String> {
    let mut plots = Vec::new();
    let mut pos = 0usize;
    let next_line = |pos: &mut usize| -> Option<String> {
        if *pos >= data.len() {
            return None;
        }
        let nl = data[*pos..].iter().position(|&b| b == b'\n').map(|k| *pos + k).unwrap_or(data.len());
        let l = String::from_utf8_lossy(&data[*pos..nl]).trim_end_matches('\r').to_string();
        *pos = nl + 1;
        Some(l)
    };
    loop {
        let mut hdr: Vec<(String, String)> = Vec::new();
        let mut vars: Vec<(String, String)> = Vec::new();
        let mut format = None;
        while let Some(line) = next_line(&mut pos) {
            if line.trim().is_empty() {
                continue;
            }
            if line.starts_with("Variables:") {
                let nv: usize = hdr.iter().find(|h| h.0 == "No. Variables").and_then(|h| h.1.parse().ok())
                    .ok_or("missing or invalid raw variable count")?;
                for _ in 0..nv {
                    let vl = next_line(&mut pos).ok_or("truncated raw variable list")?;
                    let parts: Vec<&str> = vl.split_whitespace().collect();
                    if parts.len() < 2 || parts[0].parse::<usize>().is_err() {
                        return Err("invalid raw variable list".into());
                    }
                    vars.push((parts[1].to_string(), parts.get(2).map(|s| s.to_string()).unwrap_or_default()));
                }
                continue;
            }
            if line.starts_with("Values:") || line.starts_with("Binary:") {
                format = Some(if line.starts_with("Binary") { "bin" } else { "ascii" });
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                hdr.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let Some(format) = format else {
            if !hdr.is_empty() || !vars.is_empty() {
                return Err("truncated raw header: missing Values or Binary section".into());
            }
            break;
        };
        let get = |k: &str| hdr.iter().find(|h| h.0 == k).map(|h| h.1.clone()).unwrap_or_default();
        let complex = get("Flags").to_ascii_lowercase().contains("complex");
        let npts: usize = get("No. Points").parse().map_err(|_| "missing or invalid raw point count")?;
        let nv = vars.len();
        if npts == 0 || nv == 0 {
            return Err("raw output contains no points or variables".into());
        }
        let width = if complex { 16 } else { 8 };
        let units_per_point = if format == "bin" { nv.checked_mul(width) } else { nv.checked_add(1) };
        let required = units_per_point.and_then(|units| units.checked_mul(npts))
            .ok_or("raw output dimensions are too large")?;
        let remaining = data.get(pos..).ok_or("truncated raw output data")?;
        if required > remaining.len() {
            return Err(format!("truncated raw {format} output for {npts} points"));
        }
        let mut re = vec![vec![0.0f64; npts]; nv];
        let mut im = if complex { vec![vec![0.0f64; npts]; nv] } else { Vec::new() };
        if format == "bin" {
            let buf = &remaining[..required];
            let rd = |o: usize| f64::from_le_bytes(buf[o..o + 8].try_into().unwrap());
            for i in 0..npts {
                for j in 0..nv {
                    let o = (i * nv + j) * width;
                    re[j][i] = rd(o);
                    if complex {
                        im[j][i] = rd(o + 8);
                    }
                }
            }
            pos += required;
        } else {
            // Stop before a possible following raw plot. Use byte positions
            // because an appended plot may use binary rather than ASCII.
            let mut end = remaining.len();
            for key in [b"\nTitle:".as_slice(), b"\nPlotname:"] {
                if let Some(k) = remaining.windows(key.len()).position(|window| window == key) {
                    end = end.min(k);
                }
            }
            let text = std::str::from_utf8(&remaining[..end]).map_err(|_| "invalid ASCII raw output")?;
            let mut tokens = text.split_whitespace();
            let number = |value: &str| value.parse::<f64>().map_err(|_| format!("invalid raw sample '{value}'"));
            for i in 0..npts {
                let index = tokens.next().ok_or_else(|| format!("truncated raw ASCII output at point {i} of {npts}"))?;
                index.parse::<usize>().map_err(|_| format!("invalid raw point index '{index}'"))?;
                for j in 0..nv {
                    let s = tokens.next().ok_or_else(|| format!("truncated raw ASCII output at point {i} of {npts}"))?;
                    if complex {
                        let (a, b) = s.split_once(',').ok_or_else(|| format!("invalid complex raw sample '{s}'"))?;
                        re[j][i] = number(a)?;
                        im[j][i] = number(b)?;
                    } else {
                        re[j][i] = number(s)?;
                    }
                }
            }
            if tokens.next().is_some() {
                return Err("unexpected data after the declared raw points".into());
            }
            pos += end;
        }
        let title = get("Plotname");
        let mut vectors = Vec::new();
        for (j, (vn, unit)) in vars.iter().enumerate() {
            let mut v = Vector { name: vn.clone(), unit: si_unit(unit), re: std::mem::take(&mut re[j]), im: None };
            if complex {
                let imv = std::mem::take(&mut im[j]);
                let maxre = v.re.iter().map(|x| x.abs()).fold(0.0, f64::max) + 1e-300;
                let real_unit = REAL_UNITS.contains(&unit.split_whitespace().next().unwrap_or("").to_ascii_lowercase().as_str());
                let tiny = imv.iter().all(|x| x.abs() <= 1e-12 * maxre);
                if !((j == 0 || real_unit) && tiny) {
                    v.im = Some(imv);
                }
            }
            let mut key = vn.clone();
            let mut n = 2;
            while vectors.iter().any(|x: &Vector| x.name == key) {
                key = format!("{vn}#{n}");
                n += 1;
            }
            v.name = key;
            vectors.push(v);
        }
        plots.push(Plot { name: name.into(), base: name.into(), kind: kind_from_title(&title).into(), title, vectors, sweep: None });
    }
    Ok(plots)
}

fn parse_print(text: &str, name: &str) -> Plot {
    let mut vectors = Vec::new();
    for line in text.lines() {
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            let vals: Vec<f64> = v.split(',').filter_map(|s| s.trim().parse().ok()).collect();
            if k.is_empty() || vals.is_empty() {
                continue;
            }
            vectors.push(Vector { name: k.into(), unit: String::new(), re: vec![vals[0]], im: vals.get(1).map(|x| vec![*x]) });
        }
    }
    Plot { name: name.into(), base: name.into(), kind: "op".into(), title: "Operating point".into(), vectors, sweep: None }
}

fn parse_noise_totals(text: &str, name: &str) -> Result<Vec<Plot>, String> {
    let mut scalar = parse_print(text, name);
    scalar.vectors.retain(|v| matches!(v.name.as_str(), "inoise_total" | "onoise_total"));
    let (groups, remainder) = scalar.vectors.as_chunks::<2>();
    if !remainder.is_empty() || groups.is_empty() {
        return Err("incomplete integrated noise results".into());
    }
    groups.iter().map(|pair| {
        if pair[0].name == pair[1].name {
            return Err("incomplete integrated noise results".into());
        }
        let mut vectors = pair.to_vec();
        vectors.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Plot {
            name: name.into(), base: name.into(), kind: "noise".into(),
            title: "Integrated Noise".into(), vectors, sweep: None,
        })
    }).collect()
}

fn sweep_steps(text: &str) -> Vec<Value> {
    let mut names: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let tok: Vec<String> = line.replace('"', " ").split_whitespace().map(|s| s.to_string()).collect();
        if tok.is_empty() {
            continue;
        }
        if tok[0].eq_ignore_ascii_case("STEP") {
            names = tok[1..].iter().map(|n| n.rsplit('.').next().unwrap_or(n).to_string()).collect();
            continue;
        }
        let vals: Option<Vec<f64>> = tok[1..].iter().map(|v| v.parse().ok()).collect();
        if let Some(vals) = vals {
            let mut m = serde_json::Map::new();
            for (i, v) in vals.iter().enumerate() {
                let n = names.get(i).cloned().unwrap_or_else(|| format!("p{}", i + 1));
                m.insert(n, json!(v));
            }
            out.push(Value::Object(m));
        }
    }
    out
}

fn short_name(f: &str, netlist: &str) -> String {
    let Some(name) = f.strip_prefix("spice4qucs.") else { return f.to_string() };
    if let Some(base) = name.strip_suffix(".cir.noise") {
        return format!("{base}.total");
    }
    // A suffix is a Qucs-S sweep marker only if this netlist writes the
    // corresponding metadata. It may also be part of a literal analysis name.
    for suffix in [
        ".ngspice.dc.print", ".ngspice.sens.dc.prn", ".sens.prn", ".plot", ".raw", ".print",
    ] {
        if let Some(analysis) = name.strip_suffix(suffix) {
            if matches!(suffix, ".plot" | ".raw") {
                let swept = analysis.strip_suffix("._swp_swp").or_else(|| analysis.strip_suffix("._swp"));
                if let Some(base) = swept {
                    let file = format!("spice4qucs.{base}.cir.res");
                    if netlist.lines().any(|line| line.rsplit_once('>').is_some_and(|(_, path)| {
                        path.trim().trim_matches(['"', '\'']) == file
                    })) {
                        return base.to_string();
                    }
                }
            }
            return analysis.to_string();
        }
    }
    name.split_once('.').map_or(f, |(analysis, _)| analysis).to_string()
}

fn sweep_metadata_path(workdir: &Path, output: &str, netlist: &str) -> Option<PathBuf> {
    (!output.ends_with(".print")).then(|| {
        let base = output.strip_prefix("spice4qucs.").and_then(|name| name.strip_suffix(".cir.noise"))
            .map_or_else(|| short_name(output, netlist), str::to_owned);
        workdir.join(format!("spice4qucs.{base}.cir.res"))
    })
}

fn output_files(net: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in net.lines() {
        let l = line.trim();
        let lower = l.to_ascii_lowercase();
        if lower.starts_with("write ") || lower.starts_with("wrdata ") {
            if let Some(f) = l.split_whitespace().nth(1) {
                files.push(f.to_string());
            }
        }
        if let Some((command, arguments)) = l.split_once(char::is_whitespace) {
            if command.eq_ignore_ascii_case("print") {
                if let Some((vectors, f)) = arguments.rsplit_once('>') {
                    let f = f.trim();
                    if !vectors.trim_end_matches('>').trim().is_empty() && !f.is_empty() {
                        files.push(f.to_string());
                    }
                }
            }
        }
    }
    files
}

const NO_ANALYSIS: &str =
    "the schematic contains no simulation (add one with add_simulation: tr, ac, dc ...)";
pub(crate) const NO_ANALYSIS_OUTPUT: &str =
    "the simulation has no output to save (add a net label, probe, or output equation)";

pub(crate) fn simulation_outputs(net: &str) -> Result<Vec<String>, String> {
    let mut in_control = false;
    let mut has_control = false;
    let mut has_analysis = false;
    for command in net.lines().filter_map(|line| line.split_whitespace().next()) {
        match command.to_ascii_lowercase().as_str() {
            ".control" => {
                has_control = true;
                in_control = true;
            }
            ".endc" => in_control = false,
            "ac" | "dc" | "op" | "tran" | "noise" | "sp" | "pz" | "sens" | "tf" | "disto"
            | "fft" | "fourier" | "run" if in_control => has_analysis = true,
            _ => {}
        }
    }
    let expected = output_files(net);
    if !has_control || (expected.is_empty() && !has_analysis) {
        return Err(NO_ANALYSIS.into());
    }
    if expected.is_empty() {
        return Err(NO_ANALYSIS_OUTPUT.into());
    }
    Ok(expected)
}

#[derive(Clone, Debug, Default)]
pub struct SimResult {
    pub ok: bool,
    pub plots: Vec<Plot>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub log: String,
    pub workdir: PathBuf,
    pub netlist: PathBuf,
    pub elapsed: f64,
}

impl SimResult {
    pub fn find(&self, analysis: Option<&str>) -> Result<&Plot, String> {
        if self.plots.is_empty() {
            return Err("no simulation results (run_simulation first)".into());
        }
        let Some(a) = analysis else { return Ok(&self.plots[0]) };
        let a = a.to_ascii_lowercase();
        self.plots
            .iter()
            .find(|p| p.name.to_ascii_lowercase() == a)
            .or_else(|| self.plots.iter().find(|p| p.kind == a || p.name.to_ascii_lowercase().starts_with(&a)))
            .ok_or_else(|| format!("no analysis '{a}'. Available: {}", self.plots.iter().map(|p| p.name.clone()).collect::<Vec<_>>().join(", ")))
    }
    pub fn find_all(&self, analysis: Option<&str>) -> Result<Vec<&Plot>, String> {
        if let Some(a) = analysis {
            let al = a.to_ascii_lowercase();
            if !self.plots.iter().any(|p| p.name.to_ascii_lowercase() == al) {
                let steps: Vec<&Plot> = self.plots.iter().filter(|p| p.base.to_ascii_lowercase() == al && p.sweep.is_some()).collect();
                if !steps.is_empty() {
                    return Ok(steps);
                }
            }
        }
        Ok(vec![self.find(analysis)?])
    }
    pub fn summary(&self) -> Value {
        json!({
            "ok": self.ok,
            "elapsed_s": (self.elapsed * 1000.0).round() / 1000.0,
            "analyses": self.plots.iter().map(|p| p.summary()).collect::<Vec<_>>(),
            "errors": self.errors,
            "warnings": self.warnings.iter().take(15).collect::<Vec<_>>(),
            "workdir": self.workdir.display().to_string(),
            "netlist": self.netlist.display().to_string(),
        })
    }
}

/// Absolute path without the `\\?\` prefix Windows' `canonicalize` adds.
pub fn canonical(p: &Path) -> Result<PathBuf, String> {
    let c = p.canonicalize().map_err(|e| format!("{}: {e}", p.display()))?;
    let s = c.display().to_string();
    Ok(match s.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
        _ => c,
    })
}

/// Marks a temporary copy of an unsaved schematic (see `unsaved_copy_path`).
const UNSAVED_TAG: &str = ".~unsaved-";

/// `<dir>/<stem>.~unsaved-<kind>.sch`: where the editor writes the unsaved state of a
/// schematic to simulate it without overwriting the file. It sits next to the original so
/// that relative subcircuit / library references still resolve.
pub fn unsaved_copy_path(sch_path: &Path, kind: &str) -> Result<PathBuf, String> {
    let stem = sch_path.file_stem().map(|s| s.to_string_lossy().to_string()).ok_or_else(|| format!("{}: not a file name", sch_path.display()))?;
    let dir = sch_path.parent().ok_or_else(|| format!("{}: no parent directory", sch_path.display()))?;
    Ok(dir.join(format!("{stem}{UNSAVED_TAG}{kind}.sch")))
}

pub(crate) struct SimulationInput(PathBuf);

impl SimulationInput {
    pub(crate) fn new(path: &Path, kind: &str, contents: &[u8]) -> Result<Self, String> {
        // Keep the snapshot beside its source so relative subcircuits and models resolve.
        static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
        let serial = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let key = format!("{kind}-{}-{since_epoch}-{serial}", std::process::id());
        let path = unsaved_copy_path(path, &key)?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let input = Self(path);
        let written = file.write_all(contents);
        drop(file);
        written.map_err(|e| format!("{}: {e}", input.path().display()))?;
        Ok(input)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for SimulationInput {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.path());
    }
}

/// `<dir>/<stem>_<suffix>` next to a schematic, plus the stem. A temporary unsaved copy
/// uses the work directory of its original.
pub fn work_dir(sch_path: &Path, suffix: &str) -> Result<(PathBuf, String), String> {
    let stem = sch_path.file_stem().map(|s| s.to_string_lossy().to_string()).ok_or_else(|| format!("{}: not a file name", sch_path.display()))?;
    let stem = stem.split(UNSAVED_TAG).next().unwrap_or_default().to_string();
    let dir = sch_path.parent().ok_or_else(|| format!("{}: no parent directory", sch_path.display()))?;
    Ok((dir.join(format!("{stem}_{suffix}")), stem))
}

/// DC operating point of a saved schematic (built-in netlister only, so that the
/// SPICE node names can be mapped back to the nets of the schematic).
pub struct OperatingPoint {
    /// voltage of every net (index = net index of the schematic's connectivity)
    pub net_volts: Vec<Option<f64>>,
    /// net names, same order
    pub net_names: Vec<String>,
    /// branch currents of voltage sources / probes: (element, A)
    pub currents: Vec<(String, f64)>,
    pub errors: Vec<String>,
}

impl OperatingPoint {
    pub fn json(&self) -> Value {
        let nodes: serde_json::Map<String, Value> = self
            .net_names
            .iter()
            .zip(&self.net_volts)
            .filter(|(n, _)| !n.eq_ignore_ascii_case("gnd"))
            .map(|(n, v)| (n.clone(), v.map(g6).unwrap_or(Value::Null)))
            .collect();
        let cur: serde_json::Map<String, Value> = self.currents.iter().map(|(n, v)| (n.clone(), g6(*v))).collect();
        json!({"node_voltages_V": nodes, "branch_currents_A": cur, "errors": self.errors})
    }
}

pub fn operating_point(sch_path: &Path, timeout_s: u64) -> Result<OperatingPoint, String> {
    let deadline = SimulationDeadline::new(timeout_s);
    let sch_path = canonical(sch_path)?;
    let (n, conn) = crate::spice::build_file(&sch_path, crate::spice::Mode::OperatingPoint)
        .map_err(|e| format!("cannot build the DC operating point netlist: {e}"))?;
    let (workdir, stem) = work_dir(&sch_path, "op")?;
    let _workspace_lock = lock_workspace(&workdir, &deadline)?;
    let net_path = workdir.join(format!("{stem}_op.cir"));
    std::fs::write(&net_path, &n.text).map_err(|e| e.to_string())?;
    let mut files = SpiceRunFiles::new(&workdir, &deadline);
    let r = run_netlist_until(&n.text, &workdir, &net_path, &deadline, &mut files)?;
    if !r.ok {
        return Err(format!("ngspice operating point failed:\n{}", r.errors.join("\n")));
    }
    let plot = r.plots.iter().find(|p| p.kind == "op").ok_or_else(|| format!("ngspice gave no operating point:\n{}", r.errors.join("\n")))?;
    let value = |name: &str| plot.vectors.iter().find(|v| v.name.eq_ignore_ascii_case(name) || v.name.eq_ignore_ascii_case(&format!("v({name})"))).and_then(|v| v.re.first().copied());
    let net_volts = n.node_names.iter().map(|nm| if nm == "0" { Some(0.0) } else { value(nm) }).collect();
    let currents = plot
        .vectors
        .iter()
        .filter_map(|v| {
            let l = v.name.to_ascii_lowercase();
            let el = l.strip_suffix("#branch").or_else(|| l.strip_prefix("i(").and_then(|x| x.strip_suffix(')')))?;
            Some((el.to_string(), *v.re.first()?))
        })
        .collect();
    Ok(OperatingPoint { net_volts, net_names: conn.nets.iter().map(|n| n.name.clone()).collect(), currents, errors: r.errors })
}

pub fn simulate(sch_path: &Path, timeout_s: u64) -> Result<SimResult, String> {
    simulate_impl(sch_path, timeout_s, false).map(|(result, _)| result)
}

pub(crate) type IncludeSources = BTreeMap<PathBuf, Option<Vec<u8>>>;

pub(crate) fn simulate_tracking_includes(
    sch_path: &Path,
    timeout_s: u64,
) -> Result<(SimResult, IncludeSources), String> {
    simulate_impl(sch_path, timeout_s, true)
}

fn simulate_impl(
    sch_path: &Path,
    timeout_s: u64,
    track_includes: bool,
) -> Result<(SimResult, IncludeSources), String> {
    let deadline = SimulationDeadline::new(timeout_s);
    let sch_path = canonical(sch_path)?;
    let (workdir, stem) = work_dir(&sch_path, "sim")?;
    let _workspace_lock = lock_workspace(&workdir, &deadline)?;
    let net_path = workdir.join(format!("{stem}.cir"));
    let net = netlist_with_deadline(&sch_path, &net_path, &netlister_pref(), Some(&deadline))?;
    let mut files = SpiceRunFiles::new(&workdir, &deadline);
    let result = run_netlist_until(&net, &workdir, &net_path, &deadline, &mut files)?;
    let includes = if track_includes { files.sources } else { IncludeSources::new() };
    Ok((result, includes))
}

fn external_spice_file(line: &str) -> Option<(&str, Range<usize>)> {
    let (command, arguments) = line.trim_start().split_once(char::is_whitespace)?;
    let arguments = arguments.trim_start();
    let is_library = match command.to_ascii_lowercase().as_str() {
        ".include" | ".inc" | ".incpslt" | ".inclt" => false,
        ".lib" => true,
        _ => return None,
    };
    let (filename, rest, len) = if let Some(quote @ ('"' | '\'')) = arguments.chars().next() {
        let (filename, rest) = arguments[1..].split_once(quote)?;
        (filename, rest, filename.len() + 2)
    } else {
        let (filename, rest) = arguments.split_once(char::is_whitespace).unwrap_or((arguments, ""));
        (filename, rest, filename.len())
    };
    // ".lib section" is a section declaration inside a library.
    if is_library {
        let section = rest.trim_start();
        if section.is_empty() || section.starts_with([';', '$']) || section.starts_with("//") {
            return None;
        }
    }
    let start = line.len() - arguments.len();
    (!filename.is_empty()).then_some((filename, start..start + len))
}

fn quoted_spice_path(path: &Path) -> Result<String, String> {
    let path = std::path::absolute(path).map_err(|e| format!("cannot resolve {}: {e}", path.display()))?;
    let text = path.to_str().ok_or_else(|| format!("SPICE path is not valid UTF-8: {}", path.display()))?
        .replace(std::path::MAIN_SEPARATOR, "/");
    let quote = if !text.contains('"') { '"' } else if !text.contains('\'') { '\'' } else {
        return Err(format!("cannot quote SPICE path {}", path.display()));
    };
    Ok(format!("{quote}{text}{quote}"))
}

/// Bind local model files before handing the deck to ngspice in a work folder.
/// Relative paths supplied by the simulator or found on its search path keep
/// their normal behavior when there is no matching project file.
pub(crate) fn bind_project_spice_files(netlist: &mut String, dir: &Path) -> Result<bool, String> {
    let mut replacements = Vec::new();
    let mut offset = 0;
    for line in netlist.split_inclusive('\n') {
        if let Some((filename, operand)) = external_spice_file(line) {
            let relative = Path::new(filename);
            if relative.is_relative() && !filename.starts_with(['$', '~']) {
                let candidate = dir.join(relative);
                match fs::metadata(&candidate) {
                    Ok(meta) if meta.is_file() => {
                        replacements.push((offset + operand.start..offset + operand.end, quoted_spice_path(&candidate)?));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("cannot inspect SPICE path {}: {e}", candidate.display())),
                }
            }
        }
        offset += line.len();
    }
    let changed = !replacements.is_empty();
    for (range, text) in replacements.into_iter().rev() {
        netlist.replace_range(range, &text);
    }
    Ok(changed)
}

struct SpiceRunFiles<'a> {
    workdir: &'a Path,
    deadline: &'a SimulationDeadline,
    input_dir: Option<PathBuf>,
    copies: Option<tempfile::TempDir>,
    sources: IncludeSources,
    models: Vec<SpiceModel>,
    model_indices: BTreeMap<(PathBuf, PathBuf), usize>,
}

struct SpiceModel {
    path: PathBuf,
    references: Vec<SpiceReference>,
}

struct SpiceReference {
    operand: Range<usize>,
    model: usize,
    bind_local: bool,
}

impl<'a> SpiceRunFiles<'a> {
    fn new(workdir: &'a Path, deadline: &'a SimulationDeadline) -> Self {
        Self {
            workdir, deadline, input_dir: std::env::var_os("NGSPICE_INPUT_DIR").map(PathBuf::from),
            copies: None, sources: IncludeSources::new(), models: Vec::new(), model_indices: BTreeMap::new(),
        }
    }

    fn resolve_reference(&mut self, filename: &str, dir: &Path) -> Result<Option<(PathBuf, bool)>, String> {
        let literal = !filename.starts_with(['$', '~']);
        let filename = if let Some(env_path) = filename.strip_prefix('$') {
            let (variable, rest) = env_path.split_once(['/', '\\']).unwrap_or((env_path, ""));
            std::env::var_os(variable).map(|value| PathBuf::from(value).join(rest))
        } else if let Some(rest) = filename.strip_prefix("~/") {
            std::env::home_dir().map(|home| home.join(rest))
        } else {
            Some(PathBuf::from(filename))
        };
        let Some(filename) = filename else { return Ok(None) };
        let bases = if literal {
            [Some(dir), Some(self.workdir), self.input_dir.as_deref()]
        } else {
            [Some(self.workdir), Some(dir), self.input_dir.as_deref()]
        };
        for base in bases.into_iter().flatten() {
            let path = base.join(&filename);
            if !self.sources.contains_key(&path) {
                let bytes = crate::schematic::read_file(&path)?;
                self.sources.insert(path.clone(), bytes);
            }
            if self.sources[&path].is_some() {
                let bind_local = literal && filename.is_relative() && base == dir && dir != self.workdir;
                return Ok(Some((path, bind_local)));
            }
        }
        Ok(None)
    }

    fn stage_deck(&mut self, net: &str, original: &Path) -> Result<PathBuf, String> {
        let root = self.scan_references(net.as_bytes(), self.workdir)?;
        let mut i = 0;
        while i < self.models.len() {
            let path = self.models[i].path.clone();
            let parent = path.parent().unwrap_or(self.workdir);
            let source = self.sources[&path].as_ref().unwrap().clone();
            self.models[i].references = self.scan_references(&source, parent)?;
            i += 1;
        }

        // A model needs a copy when it needs local binding or refers to a
        // copied model. Propagate through reverse links, including library
        // sections that reference other sections in the same file.
        let mut parents = vec![Vec::new(); self.models.len()];
        let mut needs_copy = vec![false; self.models.len()];
        let mut pending = Vec::new();
        for (i, model) in self.models.iter().enumerate() {
            for reference in &model.references {
                parents[reference.model].push(i);
                if reference.bind_local && !needs_copy[i] {
                    needs_copy[i] = true;
                    pending.push(i);
                }
            }
        }
        while let Some(i) = pending.pop() {
            for &parent in &parents[i] {
                if !needs_copy[parent] {
                    needs_copy[parent] = true;
                    pending.push(parent);
                }
            }
        }
        if !root.iter().any(|r| r.bind_local || needs_copy[r.model]) {
            return Ok(original.to_path_buf());
        }
        let dir = tempfile::tempdir_in(self.workdir)
            .map_err(|e| format!("cannot create temporary SPICE model directory: {e}"))?;
        let paths: Vec<_> = self.models.iter().enumerate().map(|(i, model)| {
            if needs_copy[i] { dir.path().join(format!("model-{i}.inc")) } else { model.path.clone() }
        }).collect();
        for (i, model) in self.models.iter().enumerate().filter(|(i, _)| needs_copy[*i]) {
            self.deadline.remaining("preparing SPICE model copies")?;
            let source = self.sources[&model.path].as_ref().unwrap();
            Self::write_copy(&paths[i], source, &model.references, &paths)?;
        }
        let deck = dir.path().join("netlist.cir");
        Self::write_copy(&deck, net.as_bytes(), &root, &paths)?;
        self.copies = Some(dir);
        Ok(deck)
    }

    fn scan_references(&mut self, bytes: &[u8], dir: &Path) -> Result<Vec<SpiceReference>, String> {
        self.deadline.remaining("resolving SPICE model files")?;
        let mut references = Vec::new();
        let mut offset = 0;
        for line in bytes.split_inclusive(|&b| b == b'\n') {
            if let Some((filename, operand)) = std::str::from_utf8(line).ok().and_then(external_spice_file) {
                if let Some((path, bind_local)) = self.resolve_reference(filename, dir)? {
                    let parent = path.parent().unwrap_or(self.workdir);
                    let key = (canonical(&path)?, canonical(parent)?);
                    let model = *self.model_indices.entry(key).or_insert_with(|| {
                        let i = self.models.len();
                        self.models.push(SpiceModel { path, references: Vec::new() });
                        i
                    });
                    references.push(SpiceReference {
                        operand: offset + operand.start..offset + operand.end,
                        model,
                        bind_local,
                    });
                }
            }
            offset += line.len();
        }
        Ok(references)
    }

    fn write_copy(path: &Path, bytes: &[u8], references: &[SpiceReference], paths: &[PathBuf]) -> Result<(), String> {
        let mut result = Vec::with_capacity(bytes.len());
        let mut cursor = 0;
        for r in references {
            let replacement = quoted_spice_path(&paths[r.model])?;
            result.extend_from_slice(&bytes[cursor..r.operand.start]);
            result.extend_from_slice(replacement.as_bytes());
            cursor = r.operand.end;
        }
        result.extend_from_slice(&bytes[cursor..]);
        fs::write(path, result).map_err(|e| format!("cannot write SPICE run input {}: {e}", path.display()))
    }
}

fn lock_workspace(workdir: &Path, deadline: &SimulationDeadline) -> Result<fs::File, String> {
    fs::create_dir_all(workdir).map_err(|e| format!("cannot create {}: {e}", workdir.display()))?;
    // GUI snapshots and the CLI/MCP share the project's simulation outputs. Hold
    // the workspace lock until all output files have been read into the result.
    let workspace_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(workdir.join(".qucs-rs.lock"))
        .map_err(|e| format!("cannot open simulation workspace lock: {e}"))?;
    loop {
        let remaining = deadline.remaining("waiting for the simulation workspace lock")?;
        match workspace_lock.try_lock() {
            Ok(()) => return Ok(workspace_lock),
            Err(fs::TryLockError::WouldBlock) => std::thread::sleep(remaining.min(Duration::from_millis(20))),
            Err(fs::TryLockError::Error(e)) => return Err(format!("cannot lock simulation workspace: {e}")),
        }
    }
}

/// Run an ngspice netlist (already written to `net_path` inside `workdir`).
pub fn run_netlist(net: &str, workdir: &Path, net_path: &Path, timeout_s: u64) -> Result<SimResult, String> {
    let deadline = SimulationDeadline::new(timeout_s);
    let mut files = SpiceRunFiles::new(workdir, &deadline);
    run_netlist_until(net, workdir, net_path, &deadline, &mut files)
}

fn run_netlist_until(
    net: &str,
    workdir: &Path,
    net_path: &Path,
    deadline: &SimulationDeadline,
    files: &mut SpiceRunFiles<'_>,
) -> Result<SimResult, String> {
    deadline.remaining("preparing ngspice")?;
    let workdir = workdir.to_path_buf();
    let net_path = net_path.to_path_buf();
    let expected = simulation_outputs(net)?;
    let deck = files.stage_deck(net, &net_path)?;
    let deck = deck.strip_prefix(&workdir).unwrap_or(&deck);
    for path in expected.iter().flat_map(|f| {
        std::iter::once(workdir.join(f)).chain(sweep_metadata_path(&workdir, f, net))
    }) {
        if let Err(e) = fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(format!("cannot remove previous simulation output '{}': {e}", path.display()));
            }
        }
    }
    let ng = ngspice_path()?;
    // A subprocess may inherit these handles. A regular file lets us read the
    // diagnostics already written without waiting for that process to exit.
    let capture = tempfile::NamedTempFile::new_in(&workdir)
        .map_err(|e| format!("cannot create ngspice log: {e}"))?;
    let stdout = capture.reopen().map_err(|e| format!("cannot open ngspice log: {e}"))?;
    let stderr = stdout.try_clone().map_err(|e| format!("cannot redirect ngspice diagnostics: {e}"))?;
    let timeout = deadline.remaining("preparing ngspice")?;
    let t0 = Instant::now();
    let mut child = cmd(&ng)
        .arg("-b")
        .arg(deck)
        .current_dir(&workdir)
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .map_err(|e| format!("cannot run ngspice: {e}"))?;
    let failure = match wait_for_process(&mut child, "ngspice", timeout) {
        Ok(status) if status.success() => None,
        Ok(status) => Some(format!("ngspice exited unsuccessfully ({status})")),
        Err(error) => Some(error),
    };
    let elapsed = t0.elapsed().as_secs_f64();
    let log_file = capture.as_file();
    let log_len = log_file.metadata().map_err(|e| format!("cannot stat ngspice log: {e}"))?.len();
    let mut bytes = Vec::new();
    log_file
        .take(log_len)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read ngspice log: {e}"))?;
    let mut log = String::from_utf8_lossy(&bytes).into_owned();
    if let Some(error) = &failure {
        if !log.is_empty() && !log.ends_with('\n') {
            log.push('\n');
        }
        log.push_str(error);
        log.push('\n');
    }
    let _ = fs::write(workdir.join("ngspice.log"), &log);
    let mut ok = failure.is_none();
    let mut errors: Vec<_> = failure.into_iter().collect();
    let mut warnings = Vec::new();
    for line in log.split(['\r', '\n']) {
        let t = line.trim().to_string();
        let l = t.to_ascii_lowercase();
        // ngspice can exit successfully and write a partial plot after an abort.
        if l.ends_with(" simulation(s) aborted") {
            ok = false;
        }
        let is_err = ["error", "fatal", "singular matrix", "timestep too small", "no such vector", "unknown model", "could not find", "aborted", "is not converging"]
            .iter()
            .any(|k| l.contains(k));
        if is_err {
            if !errors.contains(&t) {
                errors.push(t);
            }
        } else if l.contains("warning") && !warnings.contains(&t) {
            warnings.push(t);
        }
    }
    let mut plots = Vec::new();
    for f in &expected {
        let p = workdir.join(f);
        let Ok(data) = std::fs::read(&p) else {
            errors.push(format!("expected output '{f}' was not produced"));
            ok = false;
            continue;
        };
        let base = short_name(f, net);
        let count_before = plots.len();
        if f.ends_with(".print") {
            let plot = parse_print(&String::from_utf8_lossy(&data), &base);
            if !plot.vectors.is_empty() {
                plots.push(plot);
            }
        } else {
            let parsed = if f.ends_with(".cir.noise") {
                parse_noise_totals(&String::from_utf8_lossy(&data), &base)
            } else {
                parse_raw(&data, &base)
            };
            let mut sub = match parsed {
                Ok(plots) => plots,
                Err(error) => {
                    errors.push(format!("invalid simulation output '{f}': {error}"));
                    ok = false;
                    continue;
                }
            };
            let steps = sweep_metadata_path(&workdir, f, net)
                .and_then(|path| fs::read_to_string(path).ok())
                .map(|text| sweep_steps(&text))
                .unwrap_or_default();
            let n = sub.len();
            for (k, pl) in sub.iter_mut().enumerate() {
                pl.base = base.clone();
                pl.name = if n > 1 { format!("{base}_{}", k + 1) } else { base.clone() };
                pl.sweep = steps.get(k).cloned();
            }
            plots.extend(sub);
        }
        if plots.len() == count_before {
            errors.push(format!("expected output '{f}' contains no readable data"));
            ok = false;
        }
    }
    // Put the frequency-domain analyses before the scalar totals for default
    // plot selection, regardless of the netlister's file write order.
    plots.sort_by_key(|p| p.kind == "noise" && p.scale().is_none());
    errors.truncate(30);
    warnings.truncate(30);
    let tail: String = log.chars().rev().take(4000).collect::<Vec<_>>().into_iter().rev().collect();
    Ok(SimResult { ok, plots, errors, warnings, log: tail, workdir, netlist: net_path, elapsed })
}

/// Linear interpolation of vector `v` against scale `s` at x.
pub fn interp(s: &[f64], v: &[f64], x: f64) -> Option<f64> {
    if s.is_empty() || s.len() != v.len() {
        return None;
    }
    if s.len() == 1 {
        return (x.is_finite() && (s[0] - x).abs() <= 1e-12 * x.abs().max(1e-300)).then_some(v[0]);
    }
    for i in 0..s.len() - 1 {
        let (a, b) = (s[i], s[i + 1]);
        if (a <= x && x <= b) || (b <= x && x <= a) {
            let t = if (b - a).abs() < 1e-300 { 0.0 } else { (x - a) / (b - a) };
            return Some(v[i] + t * (v[i + 1] - v[i]));
        }
    }
    None
}
