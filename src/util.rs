//! Process execution, `oc` helpers, env-file parsing, base64, passwords, console output.

use serde_json::Value;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Instant;

pub type Res<T> = Result<T, String>;

pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
    pub fn err_text(&self) -> String {
        let t = if self.stderr.trim().is_empty() { &self.stdout } else { &self.stderr };
        let t = t.trim();
        let start = t.len().saturating_sub(800);
        let start = (start..t.len()).find(|i| t.is_char_boundary(*i)).unwrap_or(t.len());
        t[start..].to_string()
    }
}

/// Runs a program, capturing stdout/stderr; `stdin` is written then closed.
pub fn run(prog: &str, args: &[&str], stdin: Option<&[u8]>) -> Res<Out> {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = cmd.spawn().map_err(|e| format!("cannot run '{prog}': {e}"))?;
    if let Some(data) = stdin {
        let mut si = child.stdin.take().unwrap();
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = si.write_all(&data);
        });
    }
    let o = child.wait_with_output().map_err(|e| format!("'{prog}' failed: {e}"))?;
    Ok(Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    })
}

/// Runs a program with the terminal attached (output streamed to the user).
pub fn run_inherit(prog: &str, args: &[&str]) -> Res<i32> {
    let st = Command::new(prog)
        .args(args)
        .status()
        .map_err(|e| format!("cannot run '{prog}': {e}"))?;
    Ok(st.code().unwrap_or(-1))
}

fn with_ns<'a>(ns: Option<&'a str>, args: &[&'a str]) -> Vec<&'a str> {
    let mut v = Vec::with_capacity(args.len() + 2);
    if let Some(n) = ns {
        v.push("-n");
        v.push(n);
    }
    v.extend_from_slice(args);
    v
}

pub fn oc(ns: Option<&str>, args: &[&str]) -> Res<Out> {
    run("oc", &with_ns(ns, args), None)
}

/// `oc ...` that must succeed; returns stdout.
pub fn oc_ok(ns: Option<&str>, args: &[&str]) -> Res<String> {
    let o = oc(ns, args)?;
    if o.ok() {
        Ok(o.stdout)
    } else {
        Err(o.err_text())
    }
}

pub fn oc_json(ns: Option<&str>, args: &[&str]) -> Res<Value> {
    let mut a = args.to_vec();
    a.extend_from_slice(&["-o", "json"]);
    let s = oc_ok(ns, &a)?;
    serde_json::from_str(&s).map_err(|e| format!("unexpected oc output: {e}"))
}

/// Server-side apply of a manifest (YAML or JSON) read from stdin: no size-limited annotation,
/// and nothing secret ever appears on a command line.
pub fn oc_apply(ns: &str, manifest: &str) -> Res<()> {
    let o = run(
        "oc",
        &["-n", ns, "apply", "--server-side", "--force-conflicts", "--field-manager=msrkit", "-f", "-"],
        Some(manifest.as_bytes()),
    )?;
    if o.ok() {
        Ok(())
    } else {
        Err(o.err_text())
    }
}

pub fn oc_inherit(ns: &str, args: &[&str]) -> Res<()> {
    let code = run_inherit("oc", &with_ns(Some(ns), args))?;
    if code == 0 {
        Ok(())
    } else {
        Err(format!("oc {} failed", args.first().unwrap_or(&"")))
    }
}

pub fn need_login() -> Res<String> {
    let o = oc(None, &["whoami"])
        .map_err(|_| "the 'oc' CLI is required: https://mirror.openshift.com/pub/openshift-v4/clients/ocp/stable/".to_string())?;
    if !o.ok() {
        return Err("not logged in: run 'oc login --token=... --server=...' (OpenShift console > your name > Copy login command), or use 'msrkit ui'".into());
    }
    Ok(o.stdout.trim().to_string())
}

pub fn which(prog: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else { return false };
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat", ""] } else { &[""] };
    std::env::split_paths(&path).any(|d| exts.iter().any(|e| d.join(format!("{prog}{e}")).is_file()))
}

// ------------------------------------------------------------------ env files

pub fn is_key(k: &str) -> bool {
    let mut c = k.chars();
    matches!(c.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// KEY=VALUE lines; comments and blank lines ignored; surrounding quotes removed.
pub fn parse_env(text: &str, origin: &str) -> Res<Vec<(String, String)>> {
    let mut out = Vec::new();
    for line in text.lines() {
        let l = line.trim_end_matches('\r').trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let Some((k, v)) = l.split_once('=') else {
            return Err(format!("{origin}: invalid line: {l}"));
        };
        let k = k.trim();
        if !is_key(k) {
            return Err(format!("{origin}: invalid key: {k}"));
        }
        let mut v = v.trim();
        if v.len() >= 2 && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\''))) {
            v = &v[1..v.len() - 1];
        }
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

pub fn read_env_file(p: &Path) -> Res<Vec<(String, String)>> {
    match std::fs::read_to_string(p) {
        Ok(t) => parse_env(&t, &p.display().to_string()),
        Err(_) => Ok(Vec::new()),
    }
}

// ------------------------------------------------------------------ base64

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64enc(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        s.push(B64[(n >> 18) as usize & 63] as char);
        s.push(B64[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        s.push(if c.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    s
}

pub fn b64dec(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut buf, mut bits) = (0u32, 0u32);
    for ch in s.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        } as u32;
        buf = buf << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    out
}

pub fn secret_value(data: &Value, key: &str) -> Option<String> {
    data.get(key).and_then(|v| v.as_str()).map(|s| String::from_utf8_lossy(&b64dec(s)).into_owned())
}

// ------------------------------------------------------------------ random

pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    getrandom::getrandom(&mut b).expect("system random generator unavailable");
    b
}

pub fn gen_password() -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut s = String::new();
    while s.len() < 24 {
        for b in random_bytes(64) {
            if (b as usize) < A.len() * 4 && s.len() < 24 {
                s.push(A[b as usize % A.len()] as char);
            }
        }
    }
    s
}

pub fn token() -> String {
    random_bytes(24).iter().map(|b| format!("{b:02x}")).collect()
}

// ------------------------------------------------------------------ output

static START: OnceLock<Instant> = OnceLock::new();

fn color() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

pub fn step(n: u32, of: u32, label: &str) {
    let t = START.get_or_init(Instant::now).elapsed().as_secs();
    let line = format!("[{:02}:{:02}:{:02}] {n}/{of} {label}", t / 3600, t / 60 % 60, t % 60);
    if color() {
        println!("\n\x1b[1m{line}\x1b[0m");
    } else {
        println!("\n{line}");
    }
    let _ = std::io::stdout().flush();
}

pub fn info(msg: &str) {
    println!("  {msg}");
    let _ = std::io::stdout().flush();
}

pub fn init_clock() {
    START.get_or_init(Instant::now);
}

// ------------------------------------------------------------------ files

pub fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let t = e.file_type()?;
        let to = dst.join(e.file_name());
        if t.is_dir() {
            copy_dir(&e.path(), &to)?;
        } else if t.is_file() {
            std::fs::copy(e.path(), to)?;
        } else if t.is_symlink() {
            let target = std::fs::metadata(e.path())?;
            if target.is_dir() {
                copy_dir(&e.path(), &to)?;
            } else {
                std::fs::copy(e.path(), to)?;
            }
        }
    }
    Ok(())
}

pub fn subdirs(p: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(p)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(prefix: &str) -> Res<Self> {
        let p = std::env::temp_dir().join(format!("{prefix}-{}", token()));
        std::fs::create_dir_all(&p).map_err(|e| format!("cannot create {}: {e}", p.display()))?;
        Ok(TempDir(p))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_dir() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(home).join("msrkit")
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("msrkit")
    }
}

/// Where new profiles are created: $MSRKIT_PROFILES, else ./profiles if it exists, else ~/msrkit-profiles.
pub fn profiles_root() -> PathBuf {
    if let Some(p) = std::env::var_os("MSRKIT_PROFILES") {
        return PathBuf::from(p);
    }
    let local = PathBuf::from("profiles");
    if local.is_dir() {
        return std::fs::canonicalize(&local).unwrap_or(local);
    }
    home().join("msrkit-profiles")
}

pub fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 63
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}
