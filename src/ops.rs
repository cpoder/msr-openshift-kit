//! Day-2 commands: status, urls, credentials, env, secret, logs, restart, destroy, init.

use crate::deploy::{put_object, read_configmap, read_secret, secret};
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
    let s = read_secret(ns)?.ok_or_else(|| format!("no msr-secrets in namespace {ns}"))?;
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
pub fn env(ns: &str, args: &[String]) -> Res<()> {
    need_login()?;
    let mut cur = read_configmap(ns, "msr-env")?.ok_or_else(|| format!("no msr-env in namespace {ns} (deploy first)"))?;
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
    let mut cm = crate::deploy::configmap("msr-env", &[]);
    cm["data"] = serde_json::Value::Object(cur.into_iter().map(|(k, v)| (k, serde_json::Value::String(v))).collect());
    put_object(ns, &cm)?;
    info(&format!("updated: {}", set.iter().map(|x| x.0.as_str()).chain(unset.iter().map(|x| x.as_str())).collect::<Vec<_>>().join(" ")));
    restart(ns, "msr")
}

/// Secret values are read from the arguments or, with "KEY=-", from stdin (keeps them out of
/// the process list). Then restart MSR.
pub fn secret_set(ns: &str, args: &[String]) -> Res<()> {
    need_login()?;
    if args.is_empty() {
        return Err("usage: msrkit secret KEY=VALUE [...]   (KEY=- reads the value from stdin)".into());
    }
    let mut cur = read_secret(ns)?.ok_or_else(|| format!("no msr-secrets in namespace {ns} (deploy first)"))?;
    let mut keys = vec![];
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
    put_object(ns, &secret("msr-secrets", &cur))?;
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
