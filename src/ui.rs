//! `msrkit ui`: local web console. A minimal HTTP/1.1 server on 127.0.0.1 (std only), serving the
//! embedded page and a JSON API that runs the same operations as the CLI. Long operations run as
//! child `msrkit` processes ("jobs") whose output is streamed with Server-Sent Events.

use crate::assets as A;
use crate::deploy::{configmap, put_object, read_configmap, read_secret, secret, Profile};
use crate::ops::{msr_health, COMPONENTS};
use crate::util::*;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const EDITABLE: [&str; 5] = ["profile.env", "msr.env", "secrets.env", "application.properties", "kafka-topics.txt"];
const MAX_BODY: usize = 200 * 1024 * 1024;

static TOKEN: OnceLock<String> = OnceLock::new();
static JOBS: OnceLock<Mutex<Vec<Arc<Job>>>> = OnceLock::new();

struct ApiErr(u16, String);
type ApiRes = Result<Value, ApiErr>;

impl From<String> for ApiErr {
    fn from(s: String) -> Self {
        ApiErr(502, s)
    }
}
fn bad(msg: impl Into<String>) -> ApiErr {
    ApiErr(400, msg.into())
}

// ------------------------------------------------------------------ jobs

struct JobState {
    lines: Vec<String>,
    state: &'static str,
    code: Option<i32>,
    step: Option<Value>,
}

struct Job {
    id: String,
    title: String,
    started: f64,
    st: Mutex<JobState>,
    cv: Condvar,
}

impl Job {
    fn summary(&self) -> Value {
        let s = self.st.lock().unwrap();
        json!({"id": self.id, "title": self.title, "state": s.state, "code": s.code, "step": s.step,
               "lines": s.lines.len(), "started": self.started})
    }
    fn push(&self, line: String) {
        let mut s = self.st.lock().unwrap();
        if let Some(rest) = line.strip_prefix('[') {
            // "[hh:mm:ss] n/of label"
            if let Some((_, after)) = rest.split_once("] ") {
                if let Some((frac, label)) = after.split_once(' ') {
                    if let Some((n, of)) = frac.split_once('/') {
                        if let (Ok(n), Ok(of)) = (n.parse::<u32>(), of.parse::<u32>()) {
                            s.step = Some(json!({"n": n, "of": of, "label": label}));
                        }
                    }
                }
            }
        }
        s.lines.push(line);
        self.cv.notify_all();
    }
}

fn jobs() -> &'static Mutex<Vec<Arc<Job>>> {
    JOBS.get_or_init(|| Mutex::new(Vec::new()))
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            for d in it.by_ref() {
                if d.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn start_job(title: &str, args: &[String]) -> ApiRes {
    let mut list = jobs().lock().unwrap();
    if let Some(j) = list.iter().find(|j| j.st.lock().unwrap().state == "running") {
        return Err(ApiErr(409, format!("'{}' is still running", j.title)));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = Command::new(exe)
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let job = Arc::new(Job {
        id: token()[..12].to_string(),
        title: title.to_string(),
        started: SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64(),
        st: Mutex::new(JobState { lines: vec![], state: "running", code: None, step: None }),
        cv: Condvar::new(),
    });
    let readers: Vec<Box<dyn Read + Send>> =
        vec![Box::new(child.stdout.take().unwrap()), Box::new(child.stderr.take().unwrap())];
    let mut handles = vec![];
    for r in readers {
        let j = job.clone();
        handles.push(std::thread::spawn(move || {
            for line in BufReader::new(r).lines().map_while(Result::ok) {
                let l = strip_ansi(&line);
                if !l.trim().is_empty() {
                    j.push(l);
                }
            }
        }));
    }
    let j = job.clone();
    std::thread::spawn(move || {
        for h in handles {
            let _ = h.join();
        }
        let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(1);
        let mut s = j.st.lock().unwrap();
        s.code = Some(code);
        s.state = if code == 0 { "succeeded" } else { "failed" };
        j.cv.notify_all();
    });
    list.push(job.clone());
    if list.len() > 20 {
        list.remove(0);
    }
    Ok(job.summary())
}

// ------------------------------------------------------------------ helpers

fn ns_arg(v: Option<&str>) -> Result<String, ApiErr> {
    match v {
        Some(n) if valid_name(n) => Ok(n.to_string()),
        _ => Err(bad("invalid namespace")),
    }
}

fn s<'a>(b: &'a Value, k: &str) -> &'a str {
    b.get(k).and_then(|v| v.as_str()).unwrap_or("")
}

fn config_file() -> PathBuf {
    config_dir().join("ui.json")
}

fn extra_profiles() -> Vec<String> {
    std::fs::read_to_string(config_file())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["profiles"].as_array().cloned())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default()
}

fn profile_paths() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = vec![];
    let root = profiles_root();
    if let Ok(rd) = std::fs::read_dir(&root) {
        let mut ps: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.join("profile.env").is_file()).collect();
        ps.sort();
        v.extend(ps);
    }
    for p in extra_profiles() {
        let pb = PathBuf::from(p);
        if pb.join("profile.env").is_file() && !v.contains(&pb) {
            v.push(pb);
        }
    }
    v
}

fn find_profile(id: &str) -> Result<PathBuf, ApiErr> {
    profile_paths().into_iter().find(|p| p.to_string_lossy() == id).ok_or(ApiErr(404, "unknown profile".into()))
}

fn describe(p: &Path) -> Value {
    let pr = Profile::load(p);
    let (ns, img, comps) = match &pr {
        Ok(x) => (x.namespace.clone(), x.base_image.clone(), x.components.clone()),
        Err(_) => ("?".into(), String::new(), vec![]),
    };
    json!({"id": p.to_string_lossy(), "name": p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
           "path": p.to_string_lossy(), "namespace": ns, "baseImage": img, "components": comps,
           "packages": subdirs(&p.join("packages")),
           "files": EDITABLE.iter().map(|f| (f.to_string(), Value::Bool(p.join(f).is_file()))).collect::<serde_json::Map<_, _>>(),
           "hook": p.join("hooks").join("post-deploy.sh").is_file(),
           "error": pr.err()})
}

// ------------------------------------------------------------------ API handlers

fn api_session() -> ApiRes {
    let o = oc(None, &["whoami"])?;
    if !o.ok() {
        return Ok(json!({"loggedIn": false}));
    }
    let server = oc(None, &["whoami", "--show-server"])?.stdout.trim().to_string();
    let console = oc(None, &["whoami", "--show-console"])?.stdout.trim().to_string();
    Ok(json!({"loggedIn": true, "user": o.stdout.trim(), "server": server, "console": console}))
}

fn api_login(b: &Value) -> ApiRes {
    let cmd = s(b, "command");
    let find = |flag: &str| -> Option<String> {
        let mut words = cmd.split_whitespace();
        while let Some(w) = words.next() {
            if let Some(v) = w.strip_prefix(&format!("{flag}=")) {
                return Some(v.trim_matches(['\'', '"']).to_string());
            }
            if w == flag {
                return words.next().map(|v| v.trim_matches(['\'', '"']).to_string());
            }
        }
        None
    };
    let (Some(tok), Some(srv)) = (find("--token"), find("--server")) else {
        return Err(bad("paste the full 'oc login --token=... --server=...' command"));
    };
    if !srv.starts_with("https://") || !srv[8..].chars().all(|c| c.is_ascii_alphanumeric() || ".-:/".contains(c)) {
        return Err(bad("unexpected server URL"));
    }
    let t = format!("--token={tok}");
    let sv = format!("--server={srv}");
    let mut args = vec!["login", t.as_str(), sv.as_str()];
    if cmd.contains("--insecure-skip-tls-verify") {
        args.push("--insecure-skip-tls-verify=true");
    }
    let o = run("oc", &args, None)?;
    if !o.ok() {
        return Err(ApiErr(401, o.err_text().replace(&tok, "***")));
    }
    api_session()
}

fn api_namespaces() -> ApiRes {
    let o = oc(None, &["get", "deploy", "-A", "-l", "app.kubernetes.io/part-of=msr-kit", "-o", "jsonpath={range .items[*]}{.metadata.namespace}{'\\n'}{end}"])?;
    let mut names: Vec<String> = if o.ok() {
        o.stdout.split_whitespace().map(String::from).collect()
    } else {
        let mut v = vec![];
        if let Ok(p) = oc(None, &["get", "projects", "-o", "name"]) {
            for n in p.stdout.split_whitespace() {
                let n = n.rsplit('/').next().unwrap_or(n);
                if oc(Some(n), &["get", "deploy", "msr", "-o", "name"]).map(|o| o.ok()).unwrap_or(false) {
                    v.push(n.to_string());
                }
            }
        }
        v
    };
    names.sort();
    names.dedup();
    Ok(json!({"namespaces": names}))
}

fn pod_state(p: &Value) -> String {
    if !p["metadata"]["deletionTimestamp"].is_null() {
        return "terminating".into();
    }
    if p["status"]["phase"] == "Succeeded" {
        return "completed".into();
    }
    let css = p["status"]["containerStatuses"].as_array().cloned().unwrap_or_default();
    for cs in &css {
        if let Some(r) = cs["state"]["waiting"]["reason"].as_str() {
            if ["CrashLoopBackOff", "ImagePullBackOff", "ErrImagePull", "CreateContainerConfigError", "InvalidImageName"].contains(&r) {
                return format!("error:{r}");
            }
        }
    }
    let ready = !css.is_empty() && css.iter().all(|c| c["ready"].as_bool().unwrap_or(false));
    if p["status"]["phase"] == "Running" && ready { "ready".into() } else { "starting".into() }
}

fn api_status(q: &HashMap<String, String>) -> ApiRes {
    let ns = ns_arg(q.get("ns").map(|s| s.as_str()))?;
    let deps = oc_json(Some(&ns), &["get", "deploy", "-l", "app.kubernetes.io/part-of=msr-kit"])?;
    let pods = oc_json(Some(&ns), &["get", "pods"])?;
    let routes = oc_json(Some(&ns), &["get", "routes"])?;
    let pods = pods["items"].as_array().cloned().unwrap_or_default();
    let mut comps = serde_json::Map::new();
    for d in deps["items"].as_array().cloned().unwrap_or_default() {
        let name = d["metadata"]["name"].as_str().unwrap_or("").to_string();
        let mine: Vec<&Value> = pods.iter().filter(|p| p["metadata"]["labels"]["app"] == name.as_str()).collect();
        let states: Vec<String> = mine.iter().map(|p| pod_state(p)).collect();
        let restarts: u64 = mine
            .iter()
            .flat_map(|p| p["status"]["containerStatuses"].as_array().cloned().unwrap_or_default())
            .map(|c| c["restartCount"].as_u64().unwrap_or(0))
            .sum();
        let replicas = d["spec"]["replicas"].as_u64().unwrap_or(1);
        let ready = d["status"]["readyReplicas"].as_u64().unwrap_or(0);
        let state = if replicas == 0 {
            "stopped".to_string()
        } else if let Some(e) = states.iter().find(|s| s.starts_with("error")) {
            e.clone()
        } else if ready >= replicas && !states.iter().any(|s| s == "starting") {
            "ready".into()
        } else {
            "starting".into()
        };
        let image = d["spec"]["template"]["spec"]["containers"][0]["image"].as_str().unwrap_or("");
        comps.insert(name, json!({"state": state, "restarts": restarts, "image": image.rsplit('/').next().unwrap_or(image)}));
    }
    let mut urls = serde_json::Map::new();
    let mut allowed = Value::Null;
    for r in routes["items"].as_array().cloned().unwrap_or_default() {
        if let (Some(n), Some(h)) = (r["metadata"]["name"].as_str(), r["spec"]["host"].as_str()) {
            urls.insert(n.into(), Value::String(format!("https://{h}/")));
        }
        if let Some(a) = r["metadata"]["annotations"]["haproxy.router.openshift.io/ip_whitelist"].as_str() {
            allowed = Value::String(a.into());
        }
    }
    let health = if comps.contains_key("msr") { Value::from(msr_health(&ns)) } else { Value::Null };
    Ok(json!({"namespace": ns, "components": comps, "urls": urls, "msrHealth": health, "allowedCidrs": allowed}))
}

fn api_credentials(q: &HashMap<String, String>) -> ApiRes {
    let ns = ns_arg(q.get("ns").map(|s| s.as_str()))?;
    let sec = read_secret(&ns)?.ok_or(ApiErr(404, "no msr-secrets in this namespace".into()))?;
    let reveal = q.get("reveal").map(|s| s.as_str()).unwrap_or("");
    let list: Vec<Value> = sec
        .iter()
        .map(|(k, v)| json!({"key": k, "value": if k == reveal { Value::String(v.clone()) } else { Value::Null }, "length": v.chars().count()}))
        .collect();
    Ok(json!({"credentials": list, "users": {"MSR_ADMIN_PASSWORD": "MSR · Administrator",
        "TOOLS_ADMIN_PASSWORD": "Grafana, Kafka UI · admin", "DB_PASSWORD": "PostgreSQL"}}))
}

fn api_env(q: &HashMap<String, String>) -> ApiRes {
    let ns = ns_arg(q.get("ns").map(|s| s.as_str()))?;
    let env = read_configmap(&ns, "msr-env")?.unwrap_or_default();
    Ok(json!({"env": env.iter().map(|(k, v)| json!({"key": k, "value": v})).collect::<Vec<_>>()}))
}

fn api_env_apply(b: &Value) -> ApiRes {
    let ns = ns_arg(b.get("ns").and_then(|v| v.as_str()))?;
    let set = b["set"].as_object().cloned().unwrap_or_default();
    let unset: Vec<String> = b["unset"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    if set.is_empty() && unset.is_empty() {
        return Err(bad("nothing to change"));
    }
    for k in set.keys().chain(unset.iter()) {
        if !is_key(k) {
            return Err(bad(format!("invalid key: {k}")));
        }
    }
    let mut cur = read_configmap(&ns, "msr-env")?.unwrap_or_default();
    for k in &unset {
        cur.remove(k);
    }
    for (k, v) in &set {
        cur.insert(k.clone(), v.as_str().unwrap_or("").to_string());
    }
    let mut cm = configmap("msr-env", &[]);
    cm["data"] = Value::Object(cur.into_iter().map(|(k, v)| (k, Value::String(v))).collect());
    put_object(&ns, &cm)?;
    start_job("Apply endpoints", &["restart".into(), "msr".into(), "-n".into(), ns])
}

fn api_secret_apply(b: &Value) -> ApiRes {
    let ns = ns_arg(b.get("ns").and_then(|v| v.as_str()))?;
    let set = b["set"].as_object().cloned().unwrap_or_default();
    if set.is_empty() {
        return Err(bad("nothing to change"));
    }
    let mut cur = read_secret(&ns)?.unwrap_or_default();
    for (k, v) in &set {
        let v = v.as_str().unwrap_or("");
        if !is_key(k) || v.is_empty() {
            return Err(bad(format!("invalid secret: {k}")));
        }
        cur.insert(k.clone(), v.to_string());
    }
    put_object(&ns, &secret("msr-secrets", &cur))?;
    start_job("Update secrets", &["restart".into(), "msr".into(), "-n".into(), ns])
}

fn api_restart(b: &Value) -> ApiRes {
    let ns = ns_arg(b.get("ns").and_then(|v| v.as_str()))?;
    let c = b.get("component").and_then(|v| v.as_str()).unwrap_or("msr");
    if !COMPONENTS.contains(&c) {
        return Err(bad("unknown component"));
    }
    start_job(&format!("Restart {c}"), &["restart".into(), c.into(), "-n".into(), ns])
}

fn api_logs(q: &HashMap<String, String>) -> ApiRes {
    let ns = ns_arg(q.get("ns").map(|s| s.as_str()))?;
    let c = q.get("component").map(|s| s.as_str()).unwrap_or("msr");
    if !COMPONENTS.contains(&c) {
        return Err(bad("unknown component"));
    }
    let o = oc(Some(&ns), &["logs", &format!("deploy/{c}"), "--tail=400", "--all-containers=true"])?;
    Ok(json!({"text": strip_ansi(if o.stdout.is_empty() { &o.stderr } else { &o.stdout })}))
}

fn api_destroy(b: &Value) -> ApiRes {
    let ns = ns_arg(b.get("ns").and_then(|v| v.as_str()))?;
    if s(b, "confirm") != ns {
        return Err(bad("type the namespace name to confirm"));
    }
    start_job(&format!("Destroy {ns}"), &["destroy".into(), "--yes".into(), "-n".into(), ns])
}

fn api_profiles() -> ApiRes {
    Ok(json!({"root": profiles_root().to_string_lossy(), "profiles": profile_paths().iter().map(|p| describe(p)).collect::<Vec<_>>()}))
}

fn api_profile_add(b: &Value) -> ApiRes {
    let raw = s(b, "path");
    let raw = if let Some(r) = raw.strip_prefix("~/") { home().join(r) } else { PathBuf::from(raw) };
    let p = std::fs::canonicalize(&raw).map_err(|_| bad(format!("folder not found: {}", raw.display())))?;
    if !p.join("profile.env").is_file() {
        return Err(bad(format!("no profile.env in {}", p.display())));
    }
    let mut list = extra_profiles();
    let ps = p.to_string_lossy().to_string();
    if !list.contains(&ps) {
        list.push(ps);
        let f = config_file();
        let _ = std::fs::create_dir_all(f.parent().unwrap());
        std::fs::write(&f, json!({"profiles": list}).to_string()).map_err(|e| e.to_string())?;
    }
    Ok(describe(&p))
}

fn api_profile_create(b: &Value) -> ApiRes {
    let name = s(b, "name");
    if !valid_name(name) {
        return Err(bad("name: lowercase letters, digits and dashes"));
    }
    let ns = if s(b, "namespace").is_empty() { name } else { s(b, "namespace") };
    if !valid_name(ns) {
        return Err(bad("invalid namespace"));
    }
    let base = s(b, "baseImage").trim();
    if base.is_empty() || base.chars().any(|c| c.is_whitespace() || "\"'$`\\".contains(c)) {
        return Err(bad("MSR base image is required"));
    }
    let comps: Vec<&str> = b["components"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str()).filter(|c| ["kafka", "postgres", "observability"].contains(c)).collect())
        .unwrap_or_default();
    let ident = |v: &str| !v.is_empty() && v.len() < 64 && v.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_');
    let db = if s(b, "dbName").is_empty() { "app" } else { s(b, "dbName") };
    let dbu = if s(b, "dbUser").is_empty() { "app" } else { s(b, "dbUser") };
    if !ident(db) || !ident(dbu) {
        return Err(bad("database and user names: lowercase letters, digits, underscores"));
    }
    let cidrs = s(b, "allowedCidrs").trim();
    if !cidrs.chars().all(|c| c.is_ascii_hexdigit() || "./: ".contains(c)) {
        return Err(bad("allowed CIDRs: space-separated ranges"));
    }
    let root = profiles_root();
    let dest = root.join(name);
    if dest.exists() {
        return Err(ApiErr(409, format!("{} already exists", dest.display())));
    }
    let io = |e: std::io::Error| ApiErr(500, e.to_string());
    A::write_example(&dest).map_err(io)?;
    let _ = std::fs::remove_file(dest.join("hooks").join("post-deploy.sh.example"));
    let _ = std::fs::remove_file(dest.join("secrets.env.example"));
    let mut pe = format!(
        "# msr-openshift-kit profile (created by msrkit ui)\nNAMESPACE={ns}\nMSR_BASE_IMAGE={base}\nMSR_RUN_AS=1724\nMSR_MEMORY_LIMIT=3Gi\nCOMPONENTS=\"{}\"\nDB_NAME={db}\nDB_USER={dbu}\n",
        comps.join(" ")
    );
    if !cidrs.is_empty() {
        pe.push_str(&format!("ROUTE_ALLOWED_CIDRS=\"{cidrs}\"\n"));
    }
    std::fs::write(dest.join("profile.env"), pe).map_err(io)?;
    for (f, k) in [("msr.env", "msrEnv"), ("secrets.env", "secrets"), ("kafka-topics.txt", "topics"), ("application.properties", "properties")] {
        if let Some(t) = b.get(k).and_then(|v| v.as_str()) {
            std::fs::write(dest.join(f), format!("{}\n", t.trim_end())).map_err(io)?;
        }
    }
    restrict(&dest.join("secrets.env"));
    if !comps.contains(&"postgres") {
        let _ = std::fs::remove_dir_all(dest.join("db"));
    }
    let src = s(b, "packagesPath").trim();
    if !src.is_empty() {
        let sp = if let Some(r) = src.strip_prefix("~/") { home().join(r) } else { PathBuf::from(src) };
        if !sp.is_dir() {
            return Err(bad(format!("packages folder not found: {}", sp.display())));
        }
        for d in subdirs(&sp) {
            copy_dir(&sp.join(&d), &dest.join("packages").join(&d)).map_err(io)?;
        }
    }
    Ok(describe(&dest))
}

#[cfg(unix)]
fn restrict(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if p.is_file() {
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
    }
}
#[cfg(not(unix))]
fn restrict(_: &Path) {}

fn api_profile_file(q: &HashMap<String, String>, b: Option<&Value>) -> ApiRes {
    let id = b.map(|b| s(b, "id").to_string()).unwrap_or_else(|| q.get("id").cloned().unwrap_or_default());
    let file = b.map(|b| s(b, "file").to_string()).unwrap_or_else(|| q.get("file").cloned().unwrap_or_default());
    let p = find_profile(&id)?;
    if !EDITABLE.contains(&file.as_str()) {
        return Err(bad("file not editable"));
    }
    let f = p.join(&file);
    if let Some(c) = b.and_then(|b| b.get("content")).and_then(|v| v.as_str()) {
        std::fs::write(&f, format!("{}\n", c.trim_end())).map_err(|e| e.to_string())?;
        if file == "secrets.env" {
            restrict(&f);
        }
    }
    Ok(json!({"file": file, "content": std::fs::read_to_string(&f).unwrap_or_default()}))
}

fn api_packages_upload(q: &HashMap<String, String>, body: &[u8]) -> ApiRes {
    let p = find_profile(q.get("id").map(|s| s.as_str()).unwrap_or(""))?;
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(body)).map_err(|_| bad("not a zip file"))?;
    let names: Vec<String> = (0..z.len()).filter_map(|i| z.by_index(i).ok().map(|f| f.name().to_string())).filter(|n| !n.ends_with('/')).collect();
    let prefix = !names.is_empty() && names.iter().all(|n| n.starts_with("packages/"));
    for i in 0..z.len() {
        let f = z.by_index(i).map_err(|e| bad(e.to_string()))?;
        if f.enclosed_name().is_none() {
            return Err(bad(format!("unsafe path in zip: {}", f.name())));
        }
    }
    let dest = p.join("packages");
    let mut count = 0;
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(|e| bad(e.to_string()))?;
        let Some(rel) = f.enclosed_name() else { return Err(bad(format!("unsafe path in zip: {}", f.name()))) };
        let rel = if prefix { rel.strip_prefix("packages").unwrap_or(&rel).to_path_buf() } else { rel };
        if rel.as_os_str().is_empty() || rel.starts_with("__MACOSX") {
            continue;
        }
        let target = dest.join(&rel);
        if f.is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
            continue;
        }
        if let Some(d) = target.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let mut out = std::fs::File::create(&target).map_err(|e| e.to_string())?;
        std::io::copy(&mut f, &mut out).map_err(|e| e.to_string())?;
        count += 1;
    }
    Ok(json!({"files": count, "profile": describe(&p)}))
}

fn api_package_delete(b: &Value) -> ApiRes {
    let p = find_profile(s(b, "id"))?;
    let name = s(b, "package");
    let t = p.join("packages").join(name);
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') || !t.is_dir() {
        return Err(bad("unknown package"));
    }
    std::fs::remove_dir_all(&t).map_err(|e| e.to_string())?;
    Ok(describe(&p))
}

fn api_deploy(b: &Value) -> ApiRes {
    let p = find_profile(s(b, "id"))?;
    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    start_job(&format!("Deploy {name}"), &["deploy".into(), p.to_string_lossy().into()])
}

fn api_images() -> ApiRes {
    let mut seen: Vec<String> = vec![];
    for tool in ["podman", "docker"] {
        if !which(tool) {
            continue;
        }
        if let Ok(o) = run(tool, &["images", "--format", "{{.Repository}}:{{.Tag}}"], None) {
            for img in o.stdout.split_whitespace() {
                let low = img.to_lowercase();
                if low.contains("<none>") || low.contains("msr-app") {
                    continue;
                }
                let img = img.trim_start_matches("docker.io/").to_string();
                if ["msr", "microservicesruntime", "webmethods", "integrationserver"].iter().any(|k| low.contains(k)) && !seen.contains(&img) {
                    seen.push(img);
                }
            }
        }
    }
    Ok(json!({"images": seen}))
}

fn api_jobs() -> ApiRes {
    let list = jobs().lock().unwrap();
    Ok(json!({"jobs": list.iter().rev().take(10).map(|j| j.summary()).collect::<Vec<_>>()}))
}

// ------------------------------------------------------------------ HTTP

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (pct_decode(k), pct_decode(v))
        })
        .collect()
}

fn respond(st: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = st.write_all(head.as_bytes());
    let _ = st.write_all(body);
}

fn respond_json(st: &mut TcpStream, r: ApiRes) {
    match r {
        Ok(v) => respond(st, 200, "application/json", v.to_string().as_bytes()),
        Err(ApiErr(c, m)) => respond(st, c, "application/json", json!({"error": m}).to_string().as_bytes()),
    }
}

fn stream_job(st: &mut TcpStream, id: &str) {
    let job = jobs().lock().unwrap().iter().find(|j| j.id == id).cloned();
    let Some(job) = job else {
        return respond(st, 404, "application/json", br#"{"error":"unknown job"}"#);
    };
    if st.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n").is_err() {
        return;
    }
    let mut sent = 0usize;
    loop {
        let (new, state) = {
            let mut s = job.st.lock().unwrap();
            if sent >= s.lines.len() && s.state == "running" {
                s = job.cv.wait_timeout(s, Duration::from_secs(15)).unwrap().0;
            }
            (s.lines[sent.min(s.lines.len())..].to_vec(), s.state)
        };
        let mut buf = String::new();
        for l in &new {
            buf.push_str(&format!("event: line\ndata: {}\n\n", Value::String(l.clone())));
        }
        sent += new.len();
        buf.push_str(&format!("event: status\ndata: {}\n\n", job.summary()));
        if st.write_all(buf.as_bytes()).and_then(|_| st.flush()).is_err() {
            return;
        }
        if state != "running" && sent >= job.st.lock().unwrap().lines.len() {
            return;
        }
    }
}

fn handle(mut st: TcpStream) {
    let _ = st.set_read_timeout(Some(Duration::from_secs(60)));
    let mut rd = BufReader::new(match st.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut line = String::new();
    if rd.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("/").to_string());
    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut h = String::new();
        if rd.read_line(&mut h).is_err() || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let q = parse_query(query);

    // loopback Host only (DNS-rebinding protection)
    let host = headers.get("host").map(|h| h.rsplit_once(':').map(|x| x.0).unwrap_or(h).to_string()).unwrap_or_default();
    if !["127.0.0.1", "localhost", "[::1]"].contains(&host.as_str()) {
        return respond(&mut st, 403, "application/json", br#"{"error":"forbidden host"}"#);
    }
    if path == "/" || path == "/index.html" {
        return respond(&mut st, 200, "text/html; charset=utf-8", A::INDEX_HTML.as_bytes());
    }
    if !path.starts_with("/api/") {
        return respond(&mut st, 404, "application/json", br#"{"error":"not found"}"#);
    }
    let tok = headers.get("x-msrkit-token").cloned().or_else(|| q.get("token").cloned()).unwrap_or_default();
    let expected = TOKEN.get().unwrap();
    if tok.len() != expected.len() || tok.bytes().zip(expected.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) != 0 {
        return respond(&mut st, 401, "application/json", br#"{"error":"missing or wrong session token: open the URL printed by 'msrkit ui'"}"#);
    }
    if let Some(id) = path.strip_prefix("/api/jobs/").and_then(|r| r.strip_suffix("/stream")) {
        return stream_job(&mut st, id);
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if len > MAX_BODY {
        return respond(&mut st, 413, "application/json", br#"{"error":"upload too large"}"#);
    }
    let mut body = vec![0u8; len];
    if len > 0 && rd.read_exact(&mut body).is_err() {
        return;
    }
    if method == "POST" && path == "/api/profiles/packages" {
        return respond_json(&mut st, api_packages_upload(&q, &body));
    }
    let b: Value = if method == "POST" {
        match serde_json::from_slice(if body.is_empty() { b"{}" } else { &body }) {
            Ok(v) => v,
            Err(_) => return respond_json(&mut st, Err(bad("invalid JSON"))),
        }
    } else {
        Value::Null
    };
    let r = match (method.as_str(), path) {
        ("GET", "/api/session") => api_session(),
        ("POST", "/api/login") => api_login(&b),
        ("GET", "/api/namespaces") => api_namespaces(),
        ("GET", "/api/status") => api_status(&q),
        ("GET", "/api/credentials") => api_credentials(&q),
        ("GET", "/api/env") => api_env(&q),
        ("POST", "/api/env") => api_env_apply(&b),
        ("POST", "/api/secret") => api_secret_apply(&b),
        ("POST", "/api/restart") => api_restart(&b),
        ("GET", "/api/logs") => api_logs(&q),
        ("POST", "/api/destroy") => api_destroy(&b),
        ("GET", "/api/profiles") => api_profiles(),
        ("POST", "/api/profiles") => api_profile_create(&b),
        ("POST", "/api/profiles/add") => api_profile_add(&b),
        ("GET", "/api/profiles/file") => api_profile_file(&q, None),
        ("POST", "/api/profiles/file") => api_profile_file(&q, Some(&b)),
        ("POST", "/api/profiles/package/delete") => api_package_delete(&b),
        ("POST", "/api/deploy") => api_deploy(&b),
        ("GET", "/api/images") => api_images(),
        ("GET", "/api/jobs") => api_jobs(),
        _ => Err(ApiErr(404, "not found".into())),
    };
    respond_json(&mut st, r);
}

fn open_browser(url: &str) {
    let tries: Vec<(&str, Vec<String>)> = if cfg!(windows) {
        vec![("cmd", vec!["/c".into(), "start".into(), "".into(), url.replace('&', "^&")])]
    } else if cfg!(target_os = "macos") {
        vec![("open", vec![url.into()])]
    } else {
        vec![
            ("wslview", vec![url.into()]),
            ("cmd.exe", vec!["/c".into(), "start".into(), "".into(), url.replace('&', "^&")]),
            ("xdg-open", vec![url.into()]),
        ]
    };
    for (p, a) in tries {
        if which(p) && Command::new(p).args(&a).stdout(Stdio::null()).stderr(Stdio::null()).spawn().is_ok() {
            return;
        }
    }
}

pub fn serve(port: u16, browser: bool) -> Res<()> {
    if !which("oc") {
        return Err("the 'oc' CLI is required".into());
    }
    TOKEN.get_or_init(token);
    let l = TcpListener::bind(("127.0.0.1", port)).map_err(|e| format!("cannot listen on 127.0.0.1:{port}: {e}"))?;
    let url = format!("http://127.0.0.1:{port}/?token={}", TOKEN.get().unwrap());
    println!("msrkit ui running - open: {url}\n(Ctrl+C to stop)");
    if browser {
        open_browser(&url);
    }
    for st in l.incoming().flatten() {
        std::thread::spawn(move || handle(st));
    }
    Ok(())
}
