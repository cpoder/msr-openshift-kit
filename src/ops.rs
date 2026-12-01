//! Day-2 commands: status, urls, credentials, env, secret, logs, restart, grant, revoke, destroy, init.

use crate::deploy::{put_object, read_configmap, read_secret, read_secret_named, secret};
use crate::util::*;
use std::io::Write;

pub const COMPONENTS: [&str; 8] = ["msr", "kafka", "kafka-ui", "postgres", "otel-collector", "prometheus", "tempo", "grafana"];

pub fn route_host(ns: &str, name: &str) -> Option<String> {
    oc(Some(ns), &["get", "route", name, "-o", "jsonpath={.spec.host}"])
        .ok()
        .filter(|o| o.ok() && !o.stdout.trim().is_empty())
        .map(|o| o.stdout.trim().to_string())
}

pub fn print_urls(ns: &str) -> Res<()> {
    for (r, label, user) in [("msr", "MSR admin UI and APIs", "Administrator"), ("grafana", "Grafana", "admin"), ("kafka-ui", "Kafka UI", "admin")] {
        if let Some(h) = route_host(ns, r) {
            info(&format!("{label:<22}: https://{h}/   (user {user})"));
        }
    }
    Ok(())
}

/// MSR /health through the API server's service proxy: works without any TLS library and
/// regardless of route restrictions. Returns the HTTP status (0 = not reachable).
pub fn msr_health(ns: &str) -> u16 {
    let path = format!("/api/v1/namespaces/{ns}/services/msr:http/proxy/health");
    match oc(None, &["get", "--raw", &path]) {
        Ok(o) if o.ok() => 200,
        Ok(o) => {
            let t = o.err_text();
            // e.g. "Error from server (ServiceUnavailable): ... " or "... (get services http:msr:http) 503"
            if t.contains("ServiceUnavailable") || t.contains("503") {
                503
            } else if t.contains("401") || t.contains("Unauthorized") {
                401
            } else {
                0
            }
        }
        Err(_) => 0,
    }
}

pub fn status(ns: &str) -> Res<()> {
    need_login()?;
    run_inherit("oc", &["-n", ns, "get", "pods,pvc"])?;
    println!();
    print_urls(ns)?;
    let h = msr_health(ns);
    println!();
    info(&format!("MSR /health: {}", if h == 0 { "not reachable".to_string() } else { format!("HTTP {h}") }));
    Ok(())
}

pub fn credentials(ns: &str, show: bool) -> Res<()> {
    need_login()?;
    let s = read_secret(ns)?.ok_or_else(|| format!("cannot read msr-secrets in namespace {ns} (not deployed, or no permission: delegated accounts never see it)"))?;
    for (k, v) in &s {
        let shown = if show { v.clone() } else { format!("{}********", v.chars().take(2).collect::<String>()) };
        println!("  {k:<24} {shown}");
    }
    info("users: MSR = Administrator / MSR_ADMIN_PASSWORD ; Grafana and Kafka UI = admin / TOOLS_ADMIN_PASSWORD");
    Ok(())
}

pub fn restart(ns: &str, comp: &str) -> Res<()> {
    need_login()?;
    if !COMPONENTS.contains(&comp) {
        return Err(format!("unknown component '{comp}' ({})", COMPONENTS.join(", ")));
    }
    step(1, 1, &format!("restarting {comp}"));
    oc_ok(Some(ns), &["rollout", "restart", &format!("deploy/{comp}")])?;
    oc_inherit(ns, &["rollout", "status", &format!("deploy/{comp}"), "--timeout=900s"])
}

/// No argument: list. KEY=VALUE...: set. --unset KEY...: remove. Then restart MSR.
/// With --overrides: the delegated msr-user-env ConfigMap instead of msr-env.
pub fn env(ns: &str, args: &[String]) -> Res<()> {
    need_login()?;
    let cm_name = if args.iter().any(|a| a == "--overrides") { "msr-user-env" } else { "msr-env" };
    let args: Vec<String> = args.iter().filter(|a| *a != "--overrides").cloned().collect();
    let args = &args[..];
    let mut cur = read_configmap(ns, cm_name)?.ok_or_else(|| format!("no {cm_name} in namespace {ns} (deploy first)"))?;
    if args.is_empty() {
        for (k, v) in &cur {
            println!("  {k}={v}");
        }
        return Ok(());
    }
    let (mut set, mut unset) = (vec![], vec![]);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--unset" {
            for k in it.by_ref() {
                if !is_key(k) {
                    return Err(format!("invalid key: {k}"));
                }
                unset.push(k.clone());
            }
            break;
        }
        let (k, v) = a.split_once('=').ok_or_else(|| format!("expected KEY=VALUE, got: {a}"))?;
        if !is_key(k) {
            return Err(format!("invalid key: {k}"));
        }
        set.push((k.to_string(), v.to_string()));
    }
    for k in &unset {
        cur.remove(k);
    }
    for (k, v) in &set {
        cur.insert(k.clone(), v.clone());
    }
    let mut cm = crate::deploy::configmap(cm_name, &[]);
    cm["data"] = serde_json::Value::Object(cur.into_iter().map(|(k, v)| (k, serde_json::Value::String(v))).collect());
    put_object(ns, &cm)?;
    info(&format!("updated: {}", set.iter().map(|x| x.0.as_str()).chain(unset.iter().map(|x| x.as_str())).collect::<Vec<_>>().join(" ")));
    restart(ns, "msr")
}

/// Secret values are read from the arguments or, with "KEY=-", from stdin (keeps them out of
/// the process list). Then restart MSR.
pub fn secret_set(ns: &str, args: &[String]) -> Res<()> {
    need_login()?;
    let name = if args.iter().any(|a| a == "--overrides") { "msr-user-secrets" } else { "msr-secrets" };
    let args: Vec<String> = args.iter().filter(|a| *a != "--overrides").cloned().collect();
    let args = &args[..];
    if args.is_empty() {
        return Err("usage: msrkit secret KEY=VALUE [...]   (KEY=- reads the value from stdin)".into());
    }
    let mut cur = read_secret_named(ns, name)?.ok_or_else(|| format!("no {name} in namespace {ns} (deploy first)"))?;
    let mut keys = vec![];
    if let Some(i) = args.iter().position(|a| a == "--unset") {
        for k in &args[i + 1..] {
            if name == "msr-secrets" && ["MSR_ADMIN_PASSWORD", "DB_PASSWORD", "TOOLS_ADMIN_PASSWORD"].contains(&k.as_str()) {
                return Err(format!("{k} is generated by the kit and cannot be removed"));
            }
            if cur.remove(k).is_none() {
                return Err(format!("{k}: not set in {name}"));
            }
            keys.push(k.clone());
        }
        if keys.is_empty() {
            return Err("usage: msrkit secret [--overrides] --unset KEY [...]".into());
        }
        put_object(ns, &secret(name, &cur))?;
        info(&format!("removed: {}", keys.join(" ")));
        return restart(ns, "msr");
    }
    for a in args {
        let (k, v) = a.split_once('=').ok_or("expected KEY=VALUE")?;
        if !is_key(k) {
            return Err(format!("invalid key: {k}"));
        }
        let v = if v == "-" {
            let mut s = String::new();
            std::io::stdin().read_line(&mut s).map_err(|e| e.to_string())?;
            s.trim_end_matches(['\r', '\n']).to_string()
        } else {
            v.to_string()
        };
        if v.is_empty() {
            return Err(format!("{k}: empty value"));
        }
        cur.insert(k.to_string(), v);
        keys.push(k.to_string());
    }
    put_object(ns, &secret(name, &cur))?;
    info(&format!("updated: {}", keys.join(" ")));
    restart(ns, "msr")?;
    info("pods reading the secret at start (postgres, grafana, kafka-ui) keep the old value until 'msrkit restart <component>'.");
    if keys.iter().any(|k| k == "DB_PASSWORD") {
        info("note: DB_PASSWORD only applies to a new database; change the role password in PostgreSQL too (ALTER ROLE).");
    }
    Ok(())
}

pub fn logs(ns: &str, comp: &str, follow: bool) -> Res<()> {
    need_login()?;
    let d = format!("deploy/{comp}");
    let mut a = vec!["logs", d.as_str(), "--tail=200", "--all-containers=true"];
    if follow {
        a.push("-f");
    }
    oc_inherit(ns, &a)
}

pub fn destroy(ns: &str, yes: bool) -> Res<()> {
    need_login()?;
    if !yes {
        print!("Delete namespace {ns} and ALL its data? Type the namespace name to confirm: ");
        let _ = std::io::stdout().flush();
        let mut s = String::new();
        std::io::stdin().read_line(&mut s).map_err(|e| e.to_string())?;
        if s.trim() != ns {
            return Err("aborted".into());
        }
    }
    step(1, 1, &format!("deleting project {ns}"));
    oc_inherit(ns, &["delete", "project", ns, "--wait=false"])
}

pub fn init(dir: &std::path::Path) -> Res<()> {
    if dir.join("profile.env").exists() {
        return Err(format!("{} already contains a profile", dir.display()));
    }
    crate::assets::write_example(dir).map_err(|e| e.to_string())?;
    info(&format!("profile created in {}", dir.display()));
    info("next: edit profile.env (NAMESPACE, MSR_BASE_IMAGE), add packages/, then: msrkit deploy <dir>");
    Ok(())
}

/// Who gets access: an OpenShift user, or a service account created in the namespace (for people
/// who cannot log in to the cluster, e.g. when the identity provider is managed by the platform).
pub enum Grantee {
    User(String),
    ServiceAccount(String),
}

fn label_of(g: &Grantee) -> String {
    let n = match g {
        Grantee::User(u) => format!("user-{u}"),
        Grantee::ServiceAccount(s) => format!("sa-{s}"),
    };
    n.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).take(63).collect()
}

/// Read access to the namespace (no secrets, no exec) + edit the delegated overrides
/// (msr-user-env, msr-user-secrets) + restart MSR. With a service account, writes a kubeconfig.
pub fn grant(ns: &str, g: &Grantee, kubeconfig_out: Option<&std::path::Path>) -> Res<()> {
    need_login()?;
    let total = if matches!(g, Grantee::ServiceAccount(_)) { 4 } else { 2 };
    step(1, total, "role msrkit-delegate");
    let role = serde_json::json!({
        "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "Role",
        "metadata": {"name": "msrkit-delegate", "labels": {"app.kubernetes.io/managed-by": "msrkit"}},
        "rules": [
            {"apiGroups": [""], "resources": ["configmaps"], "resourceNames": ["msr-user-env"], "verbs": ["get", "update", "patch"]},
            {"apiGroups": [""], "resources": ["secrets"], "resourceNames": ["msr-user-secrets"], "verbs": ["get", "update", "patch"]},
            {"apiGroups": ["apps"], "resources": ["deployments"], "resourceNames": ["msr"], "verbs": ["get", "patch"]},
            {"apiGroups": [""], "resources": ["services/proxy"], "resourceNames": ["msr", "msr:http"], "verbs": ["get"]}
        ]
    });
    oc_apply(ns, &role.to_string())?;
    let label = label_of(g);
    let subject = match g {
        Grantee::User(u) => serde_json::json!({"apiGroup": "rbac.authorization.k8s.io", "kind": "User", "name": u}),
        Grantee::ServiceAccount(s) => {
            if !valid_name(s) {
                return Err(format!("invalid service account name: {s}"));
            }
            step(2, total, &format!("service account {s}"));
            let sa = serde_json::json!({"apiVersion": "v1", "kind": "ServiceAccount",
                "metadata": {"name": s, "labels": {"app.kubernetes.io/managed-by": "msrkit", "msrkit/grantee": label}}});
            oc_apply(ns, &sa.to_string())?;
            serde_json::json!({"kind": "ServiceAccount", "name": s, "namespace": ns})
        }
    };
    step(if total == 4 { 3 } else { 2 }, total, "role bindings");
    for (name, kind, rname) in [(format!("msrkit-view-{label}"), "ClusterRole", "view"), (format!("msrkit-delegate-{label}"), "Role", "msrkit-delegate")] {
        let rb = serde_json::json!({
            "apiVersion": "rbac.authorization.k8s.io/v1", "kind": "RoleBinding",
            "metadata": {"name": name, "labels": {"app.kubernetes.io/managed-by": "msrkit", "msrkit/grantee": label}},
            "roleRef": {"apiGroup": "rbac.authorization.k8s.io", "kind": kind, "name": rname},
            "subjects": [subject]
        });
        oc_apply(ns, &rb.to_string())?;
    }
    if let Grantee::ServiceAccount(s) = g {
        step(4, total, "long-lived token and kubeconfig");
        let tok_name = format!("{s}-token");
        let sec = serde_json::json!({"apiVersion": "v1", "kind": "Secret", "type": "kubernetes.io/service-account-token",
            "metadata": {"name": tok_name, "annotations": {"kubernetes.io/service-account.name": s},
                         "labels": {"app.kubernetes.io/managed-by": "msrkit", "msrkit/grantee": label}}});
        oc_apply(ns, &sec.to_string())?;
        let mut token = String::new();
        for _ in 0..30 {
            let o = oc(Some(ns), &["get", "secret", &tok_name, "-o", "json"])?;
            if o.ok() {
                let v: serde_json::Value = serde_json::from_str(&o.stdout).map_err(|e| e.to_string())?;
                if let Some(t) = secret_value(&v["data"], "token") {
                    token = t;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        if token.is_empty() {
            return Err(format!("token of {tok_name} not populated"));
        }
        let server = oc(None, &["whoami", "--show-server"])?.stdout.trim().to_string();
        let out = kubeconfig_out.map(|p| p.to_path_buf()).unwrap_or_else(|| std::path::PathBuf::from(format!("kubeconfig-{ns}-{s}")));
        let kc = format!(
            "apiVersion: v1\nkind: Config\nclusters:\n- name: {ns}\n  cluster:\n    server: {server}\nusers:\n- name: {s}\n  user:\n    token: {token}\ncontexts:\n- name: {ns}\n  context: {{cluster: {ns}, user: {s}, namespace: {ns}}}\ncurrent-context: {ns}\n"
        );
        write_private(&out, &kc)?;
        info(&format!("kubeconfig written to {} (contains a token: share it through a secure channel)", out.display()));
        info(&format!("usage: KUBECONFIG={} msrkit -n {ns} status", out.display()));
    }
    let who = match g {
        Grantee::User(u) => u.clone(),
        Grantee::ServiceAccount(s) => format!("service account {s}"),
    };
    info(&format!("{who} can now: view {ns} (pods, logs, config), set overrides with 'msrkit env --overrides' / 'msrkit secret --overrides', restart msr"));
    Ok(())
}

pub fn revoke(ns: &str, g: &Grantee) -> Res<()> {
    need_login()?;
    let label = label_of(g);
    step(1, 1, &format!("removing access ({label})"));
    let sel = format!("msrkit/grantee={label}");
    oc_ok(Some(ns), &["delete", "rolebinding,secret,serviceaccount", "-l", &sel, "--ignore-not-found"])?;
    Ok(())
}

fn write_private(path: &std::path::Path, content: &str) -> Res<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(content.as_bytes()).map_err(|e| e.to_string())
}
