//! `msrkit deploy <profile>`: builds the MSR image, pushes it, and deploys the stack.

use crate::assets as A;
use crate::util::*;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const GENERATED_SECRETS: [&str; 3] = ["MSR_ADMIN_PASSWORD", "DB_PASSWORD", "TOOLS_ADMIN_PASSWORD"];
const PART_OF: &str = "msr-kit";

pub struct Profile {
    pub dir: PathBuf,
    pub namespace: String,
    pub base_image: String,
    pub run_as: String,
    pub memory_limit: String,
    pub components: Vec<String>,
    pub db_name: String,
    pub db_user: String,
    pub storage_class: String,
    pub allowed_cidrs: String,
    pub image_registry: String,
    pub container_tool: String,
    pub tz: String,
}

impl Profile {
    pub fn load(dir: &Path) -> Res<Profile> {
        let dir = std::fs::canonicalize(dir).map_err(|_| format!("profile directory not found: {}", dir.display()))?;
        let pe = dir.join("profile.env");
        if !pe.is_file() {
            return Err(format!("{} not found (create a profile with 'msrkit init <dir>')", pe.display()));
        }
        let kv: BTreeMap<String, String> = read_env_file(&pe)?.into_iter().collect();
        let g = |k: &str, d: &str| kv.get(k).cloned().filter(|v| !v.is_empty()).unwrap_or_else(|| d.to_string());
        let p = Profile {
            namespace: g("NAMESPACE", "msr-poc"),
            base_image: g("MSR_BASE_IMAGE", ""),
            run_as: g("MSR_RUN_AS", "1724"),
            memory_limit: g("MSR_MEMORY_LIMIT", "3Gi"),
            components: kv
                .get("COMPONENTS")
                .cloned()
                .unwrap_or_else(|| "kafka postgres observability".into())
                .split_whitespace()
                .map(String::from)
                .collect(),
            db_name: g("DB_NAME", "app"),
            db_user: g("DB_USER", "app"),
            storage_class: g("STORAGE_CLASS", ""),
            allowed_cidrs: g("ROUTE_ALLOWED_CIDRS", ""),
            image_registry: g("IMAGE_REGISTRY", ""),
            container_tool: g("CONTAINER_TOOL", ""),
            tz: g("TZ_NAME", "UTC"),
            dir,
        };
        if !valid_name(&p.namespace) {
            return Err(format!("NAMESPACE '{}' is not a valid OpenShift name", p.namespace));
        }
        for c in &p.components {
            if !["kafka", "postgres", "observability"].contains(&c.as_str()) {
                return Err(format!("unknown component '{c}' in COMPONENTS (kafka postgres observability)"));
            }
        }
        if !p.run_as.chars().all(|c| c.is_ascii_digit()) {
            return Err("MSR_RUN_AS must be a numeric UID".into());
        }
        Ok(p)
    }
    pub fn has(&self, c: &str) -> bool {
        self.components.iter().any(|x| x == c)
    }
}

// ------------------------------------------------------------------ k8s objects

fn labels() -> Value {
    json!({"app.kubernetes.io/part-of": PART_OF})
}

/// Creates or fully replaces a ConfigMap/Secret (exact content, no size-limited annotation).
pub fn put_object(ns: &str, obj: &Value) -> Res<()> {
    let kind = obj["kind"].as_str().unwrap_or("").to_lowercase();
    let name = obj["metadata"]["name"].as_str().unwrap_or("");
    let exists = oc(Some(ns), &["get", &kind, name, "-o", "name"])?.ok();
    let body = obj.to_string();
    let o = run("oc", &["-n", ns, if exists { "replace" } else { "create" }, "-f", "-"], Some(body.as_bytes()))?;
    if o.ok() {
        Ok(())
    } else {
        Err(format!("{kind}/{name}: {}", o.err_text()))
    }
}

pub fn configmap(name: &str, files: &[(String, Vec<u8>)]) -> Value {
    let (mut data, mut bin) = (Map::new(), Map::new());
    for (k, v) in files {
        match std::str::from_utf8(v) {
            Ok(s) => {
                data.insert(k.clone(), Value::String(s.to_string()));
            }
            Err(_) => {
                bin.insert(k.clone(), Value::String(b64enc(v)));
            }
        }
    }
    let mut o = json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": name, "labels": labels()}, "data": data});
    if !bin.is_empty() {
        o["binaryData"] = Value::Object(bin);
    }
    o
}

pub fn secret(name: &str, values: &BTreeMap<String, String>) -> Value {
    let data: Map<String, Value> = values.iter().map(|(k, v)| (k.clone(), Value::String(b64enc(v.as_bytes())))).collect();
    json!({"apiVersion": "v1", "kind": "Secret", "type": "Opaque", "metadata": {"name": name, "labels": labels()}, "data": data})
}

pub fn read_secret(ns: &str) -> Res<Option<BTreeMap<String, String>>> {
    read_secret_named(ns, "msr-secrets")
}

pub fn read_secret_named(ns: &str, name: &str) -> Res<Option<BTreeMap<String, String>>> {
    let o = oc(Some(ns), &["get", "secret", name, "-o", "json"])?;
    if !o.ok() {
        return Ok(None);
    }
    let v: Value = serde_json::from_str(&o.stdout).map_err(|e| e.to_string())?;
    let mut m = BTreeMap::new();
    if let Some(d) = v["data"].as_object() {
        for k in d.keys() {
            m.insert(k.clone(), secret_value(&v["data"], k).unwrap_or_default());
        }
    }
    Ok(Some(m))
}

pub fn read_configmap(ns: &str, name: &str) -> Res<Option<BTreeMap<String, String>>> {
    let o = oc(Some(ns), &["get", "configmap", name, "-o", "json"])?;
    if !o.ok() {
        return Ok(None);
    }
    let v: Value = serde_json::from_str(&o.stdout).map_err(|e| e.to_string())?;
    Ok(Some(
        v["data"]
            .as_object()
            .map(|d| d.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string())).collect())
            .unwrap_or_default(),
    ))
}

fn files_in(dir: &Path, exts: &[&str]) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.path().is_file())
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    exts.iter().any(|x| n.ends_with(x))
                })
                .filter_map(|e| std::fs::read(e.path()).ok().map(|d| (e.file_name().to_string_lossy().into_owned(), d)))
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

pub fn render(manifest: &str, image: &str, p: &Profile) -> String {
    manifest
        .lines()
        .filter(|l| !(p.storage_class.is_empty() && l.contains("__STORAGE_CLASS__")))
        .map(|l| {
            l.replace("__MSR_IMAGE__", image)
                .replace("__MSR_MEMORY_LIMIT__", &p.memory_limit)
                .replace("__STORAGE_CLASS__", &p.storage_class)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ------------------------------------------------------------------ image

/// Content key of the application image: base image ID + UID + recipe + every file of
/// packages/ and data/. Same key = same image, so the build and the push can be skipped.
fn content_key(p: &Profile, tool: &str, pkgs: &[String]) -> String {
    use std::hash::{Hash, Hasher};
    fn walk(dir: &Path, rel: &str, h: &mut std::collections::hash_map::DefaultHasher) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).map(|r| r.filter_map(|e| e.ok()).collect()).unwrap_or_default();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let name = format!("{rel}/{}", e.file_name().to_string_lossy());
            let path = e.path();
            if path.is_dir() {
                walk(&path, &name, h);
            } else if let Ok(data) = std::fs::read(&path) {
                name.hash(h);
                data.hash(h);
            }
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let id = run(tool, &["image", "inspect", "--format", "{{.Id}}", &p.base_image], None)
        .ok()
        .filter(|o| o.ok())
        .map(|o| o.stdout.trim().to_string())
        .or_else(|| run("docker", &["image", "inspect", "--format", "{{.Id}}", &p.base_image], None).ok().filter(|o| o.ok()).map(|o| o.stdout.trim().to_string()))
        .unwrap_or_else(|| p.base_image.clone());
    (id, &p.run_as, A::DOCKERFILE).hash(&mut h);
    for d in pkgs {
        walk(&p.dir.join("packages").join(d), d, &mut h);
    }
    walk(&p.dir.join("data"), "data", &mut h);
    format!("c{:016x}", h.finish())
}

fn pick_tool(p: &Profile) -> Res<String> {
    if !p.container_tool.is_empty() {
        return Ok(p.container_tool.clone());
    }
    for t in ["podman", "docker"] {
        if which(t) {
            return Ok(t.into());
        }
    }
    Err("podman or docker is required to build the MSR image".into())
}

fn build_and_push(p: &Profile) -> Res<String> {
    let tool = pick_tool(p)?;
    let tmp = TempDir::new("msrkit-image")?;
    let ctx = &tmp.0;
    let io = |e: std::io::Error| e.to_string();
    std::fs::write(ctx.join("Dockerfile"), A::DOCKERFILE).map_err(io)?;
    std::fs::create_dir_all(ctx.join("packages")).map_err(io)?;
    std::fs::create_dir_all(ctx.join("data")).map_err(io)?;
    let pk = p.dir.join("packages");
    let pkgs = subdirs(&pk);
    for d in &pkgs {
        copy_dir(&pk.join(d), &ctx.join("packages").join(d)).map_err(io)?;
    }
    if p.dir.join("data").is_dir() {
        copy_dir(&p.dir.join("data"), &ctx.join("data")).map_err(io)?;
    }
    info(&format!("packages: {}", if pkgs.is_empty() { "(none)".into() } else { pkgs.join(" ") }));

    let tag = content_key(p, &tool, &pkgs);
    if p.image_registry.is_empty()
        && oc(Some(&p.namespace), &["get", "istag", &format!("msr-app:{tag}"), "-o", "name"])?.ok()
    {
        info(&format!("unchanged since the last deploy: reusing image msr-app:{tag}"));
        return Ok(format!("image-registry.openshift-image-registry.svc:5000/{}/msr-app:{tag}", p.namespace));
    }
    let mut tls: Vec<&str> = vec![];
    let (push_ref, pull_ref);
    if !p.image_registry.is_empty() {
        push_ref = format!("{}/msr-app:{tag}", p.image_registry.trim_end_matches('/'));
        pull_ref = push_ref.clone();
        info(&format!("pushing to {} (log in to it with {tool} first)", p.image_registry));
    } else {
        oc_ok(None, &["patch", "configs.imageregistry.operator.openshift.io/cluster", "--type", "merge", "-p", r#"{"spec":{"defaultRoute":true}}"#])
            .map_err(|e| format!("cannot expose the cluster image registry: {e}"))?;
        let mut reg = String::new();
        for _ in 0..60 {
            reg = oc(Some("openshift-image-registry"), &["get", "route", "default-route", "-o", "jsonpath={.spec.host}"])?
                .stdout
                .trim()
                .to_string();
            if !reg.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
        if reg.is_empty() {
            return Err("the cluster image registry route did not appear (is the image registry enabled?)".into());
        }
        push_ref = format!("{reg}/{}/msr-app:{tag}", p.namespace);
        pull_ref = format!("image-registry.openshift-image-registry.svc:5000/{}/msr-app:{tag}", p.namespace);
        if tool == "podman" {
            tls.push("--tls-verify=false");
        }
        let token = oc_ok(None, &["whoami", "-t"])?;
        let mut args = vec!["login"];
        args.extend(&tls);
        args.extend(["-u", "unused", "--password-stdin", reg.as_str()]);
        let o = run(&tool, &args, Some(token.trim().as_bytes()))?;
        if !o.ok() {
            return Err(format!(
                "{tool} login to {reg} failed: {} (with docker, declare {reg} in 'insecure-registries' or use podman)",
                o.err_text()
            ));
        }
    }
    if tool == "podman" && !run("podman", &["image", "exists", &p.base_image], None)?.ok() && which("docker")
        && run("docker", &["image", "inspect", &p.base_image], None)?.ok()
    {
        info(&format!("copying {} from the local Docker engine to podman", p.base_image));
        let o = run("podman", &["pull", "-q", &format!("docker-daemon:{}", p.base_image)], None)?;
        if !o.ok() {
            return Err(o.err_text());
        }
    }
    let ctx_s = ctx.to_string_lossy().to_string();
    let base_arg = format!("BASE_IMAGE={}", p.base_image);
    let uid_arg = format!("RUN_AS={}", p.run_as);
    let o = run(&tool, &["build", "-q", "--build-arg", &base_arg, "--build-arg", &uid_arg, "-t", &push_ref, &ctx_s], None)?;
    if !o.ok() {
        return Err(format!("image build failed: {}", o.err_text()));
    }
    let mut args = vec!["push"];
    args.extend(&tls);
    args.push(&push_ref);
    let code = run_inherit(&tool, &args)?;
    let _ = run(&tool, &["rmi", &push_ref], None);
    if code != 0 {
        return Err("image push failed".into());
    }
    Ok(pull_ref)
}

// ------------------------------------------------------------------ deploy

pub fn deploy(profile_dir: &Path, ns_override: Option<&str>) -> Res<()> {
    init_clock();
    let mut p = Profile::load(profile_dir)?;
    if let Some(n) = ns_override {
        p.namespace = n.to_string();
    }
    if p.base_image.is_empty() {
        return Err(format!("MSR_BASE_IMAGE is not set in {}", p.dir.join("profile.env").display()));
    }
    let user = need_login()?;
    let ns = p.namespace.clone();
    let ns = ns.as_str();

    step(1, 8, &format!("project {ns} and permissions (as {user})"));
    if !oc(None, &["get", "project", ns, "-o", "name"])?.ok() {
        oc_ok(None, &["new-project", ns, "--display-name=webMethods MSR"])?;
    }
    // public images (postgres, kafka, grafana, tempo...) run with the fixed UIDs they were built for
    oc_ok(None, &["adm", "policy", "add-scc-to-user", "anyuid", "-z", "default", "-n", ns])
        .map_err(|e| format!("cannot grant the 'anyuid' SCC (cluster-admin needed; TechZone gives you kubeadmin): {e}"))?;

    step(2, 8, "secrets (generated on first deploy, kept afterwards)");
    let mut sec = read_secret(ns)?.unwrap_or_default();
    let mut added = vec![];
    for k in GENERATED_SECRETS {
        if !sec.contains_key(k) {
            sec.insert(k.into(), gen_password());
            added.push(k.to_string());
        }
    }
    for (k, v) in read_env_file(&p.dir.join("secrets.env"))? {
        if sec.contains_key(&k) {
            continue; // never overwritten by a deploy: use 'msrkit secret'
        }
        let v = match v.strip_prefix('@') {
            Some(src) => sec.get(src).cloned().ok_or_else(|| format!("secrets.env: {k}=@{src}: no such generated secret"))?,
            None => v,
        };
        sec.insert(k.clone(), v);
        added.push(k);
    }
    if !added.is_empty() {
        put_object(ns, &secret("msr-secrets", &sec))?;
        info(&format!("added: {}", added.join(" ")));
    } else {
        info("unchanged");
    }

    step(3, 8, "configuration");
    let mut env = read_configmap(ns, "msr-env")?.unwrap_or_default();
    let defaults = [
        ("KAFKA_BOOTSTRAP_SERVERS", "kafka:19092".to_string()),
        ("DB_HOST", "postgres".into()),
        ("DB_PORT", "5432".into()),
        ("DB_NAME", p.db_name.clone()),
        ("DB_USER", p.db_user.clone()),
        ("JAVA_MIN_MEM", "512M".into()),
        ("JAVA_MAX_MEM", "2048M".into()),
        ("TZ", p.tz.clone()),
    ];
    for (k, v) in defaults {
        env.entry(k.to_string()).or_insert(v);
    }
    for (k, v) in read_env_file(&p.dir.join("msr.env"))? {
        env.insert(k, v);
    }
    let env_files: Vec<(String, Vec<u8>)> = vec![];
    let mut cm_env = configmap("msr-env", &env_files);
    cm_env["data"] = Value::Object(env.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect());
    put_object(ns, &cm_env)?;
    // Delegated overrides: created empty once, then owned by the people given access (msrkit grant).
    if !oc(Some(ns), &["get", "configmap", "msr-user-env", "-o", "name"])?.ok() {
        put_object(ns, &configmap("msr-user-env", &[]))?;
    }
    if !oc(Some(ns), &["get", "secret", "msr-user-secrets", "-o", "name"])?.ok() {
        put_object(ns, &secret("msr-user-secrets", &BTreeMap::new()))?;
    }
    let mut props = format!("{}\n", A::BASE_PROPERTIES);
    if let Ok(t) = std::fs::read_to_string(p.dir.join("application.properties")) {
        props.push_str(&t);
    }
    put_object(ns, &configmap("msr-config", &[("application.properties".into(), props.into_bytes())]))?;
    if p.has("kafka") {
        let topics = std::fs::read(p.dir.join("kafka-topics.txt")).unwrap_or_else(|_| b"# no topics\n".to_vec());
        put_object(ns, &configmap("kafka-topics", &[("kafka-topics.txt".into(), topics)]))?;
    }
    if p.has("postgres") {
        let files = files_in(&p.dir.join("db"), &[".sql", ".sql.gz", ".sh"]);
        let size: usize = files.iter().map(|f| f.1.len()).sum();
        if size > 900_000 {
            return Err(format!("db/ holds {size} bytes: keep init scripts under ~900 KB (compress with gzip, or load data from a hook)"));
        }
        put_object(ns, &configmap("db-init", &files))?;
    }
    if p.has("observability") {
        put_object(ns, &configmap("otelcol-config", &[("config.yaml".into(), A::OTELCOL.into())]))?;
        put_object(ns, &configmap("tempo-config", &[("tempo.yaml".into(), A::TEMPO.into())]))?;
        put_object(ns, &configmap("prometheus-config", &[("prometheus.yml".into(), A::PROMETHEUS.into())]))?;
        let mut ds = vec![("datasources.yaml".to_string(), A::GRAFANA_DATASOURCES.as_bytes().to_vec())];
        ds.extend(files_in(&p.dir.join("grafana").join("datasources"), &[".yaml", ".yml"]));
        put_object(ns, &configmap("grafana-datasources", &ds))?;
        put_object(ns, &configmap("grafana-dashboard-provider", &[("dashboards.yaml".into(), A::GRAFANA_PROVIDER.into())]))?;
        let mut db = vec![("msr-technical.json".to_string(), A::GRAFANA_DASHBOARD.as_bytes().to_vec())];
        db.extend(files_in(&p.dir.join("grafana").join("dashboards"), &[".json"]));
        put_object(ns, &configmap("grafana-dashboards", &db))?;
    }
    info("applied");

    step(4, 8, &format!("MSR image: {} + profile packages", p.base_image));
    let image = build_and_push(&p)?;
    info(&format!("image: {image}"));

    step(5, 8, &format!("workloads (msr {})", p.components.join(" ")));
    for (c, m) in [("postgres", A::MANIFEST_POSTGRES), ("kafka", A::MANIFEST_KAFKA), ("observability", A::MANIFEST_OBSERVABILITY)] {
        if p.has(c) {
            if c == "kafka" {
                let _ = oc(Some(ns), &["delete", "job", "kafka-init", "--ignore-not-found"]);
            }
            oc_apply(ns, &render(m, &image, &p)).map_err(|e| format!("{c}: {e}"))?;
            info(&format!("{c} applied"));
        }
    }
    oc_apply(ns, &render(A::MANIFEST_MSR, &image, &p)).map_err(|e| format!("msr: {e}"))?;
    info("msr applied");
    if !p.allowed_cidrs.is_empty() {
        let routes = oc_ok(Some(ns), &["get", "route", "-l", "app.kubernetes.io/part-of=msr-kit", "-o", "name"])?;
        let ann = format!("haproxy.router.openshift.io/ip_whitelist={}", p.allowed_cidrs);
        for r in routes.split_whitespace() {
            oc_ok(Some(ns), &["annotate", r, &ann, "--overwrite"])?;
        }
        info(&format!("routes restricted to: {}", p.allowed_cidrs));
    }

    step(6, 8, "waiting for the stack (first start pulls images: 5-10 minutes)");
    let mut wait = vec![];
    if p.has("postgres") {
        wait.push("postgres");
    }
    if p.has("kafka") {
        wait.push("kafka");
    }
    if p.has("observability") {
        wait.push("grafana");
    }
    wait.push("msr");
    for d in wait {
        oc_inherit(ns, &["rollout", "status", &format!("deploy/{d}"), "--timeout=1200s"])?;
    }
    if p.has("kafka") {
        oc_ok(Some(ns), &["wait", "--for=condition=complete", "job/kafka-init", "--timeout=600s"])?;
        info("kafka topics created");
    }

    step(7, 8, "profile hook");
    let hook = p.dir.join("hooks").join("post-deploy.sh");
    if hook.is_file() {
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("bash");
            c.arg(&hook);
            c
        } else {
            std::process::Command::new(&hook)
        };
        let st = cmd
            .env("NAMESPACE", ns)
            .env("PROFILE_DIR", &p.dir)
            .status()
            .map_err(|e| format!("cannot run {}: {e}", hook.display()))?;
        if !st.success() {
            return Err("post-deploy hook failed".into());
        }
    } else {
        info("none (hooks/post-deploy.sh)");
    }

    step(8, 8, "done");
    crate::ops::print_urls(ns)?;
    println!();
    info(&format!("credentials: msrkit credentials --show -n {ns}"));
    Ok(())
}
