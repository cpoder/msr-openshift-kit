//! msrkit - deploy and operate IBM webMethods Microservices Runtime (MSR) stacks on OpenShift.

mod assets;
mod deploy;
mod ops;
mod ui;
mod util;

use std::path::PathBuf;

const USAGE: &str = "msrkit - deploy and operate an IBM webMethods Microservices Runtime (MSR) stack on OpenShift

Usage:
  msrkit init <dir>                    create a commented profile to start from
  msrkit deploy <profile-dir>          build the MSR image, push it, deploy everything (idempotent)
  msrkit status                        pods, volumes, public URLs and MSR health
  msrkit urls                          public URLs only
  msrkit credentials [--show]          user names and passwords (masked unless --show)
  msrkit env [KEY=VALUE ...]           show or change MSR environment variables, then restart MSR
  msrkit env --unset KEY [...]         remove MSR environment variables, then restart MSR
  msrkit secret KEY=VALUE [...]        change secrets (KEY=- reads the value from stdin), then restart MSR
  msrkit secret --unset KEY [...]      remove secrets (not the generated ones), then restart MSR
                                       env and secret take --overrides to write the delegated
                                       msr-user-env / msr-user-secrets (they win over the rest)
  msrkit logs [component] [-f]         show (or follow) logs (default: msr)
  msrkit restart [component]           restart a component (default: msr)
  msrkit grant <user>                  let an OpenShift user view the namespace, set the
                                       delegated overrides and restart MSR
  msrkit grant --service-account <name> [--kubeconfig <file>]
                                       same for a service account, writes its kubeconfig
  msrkit revoke <user> | --service-account <name>
                                       remove that access
  msrkit destroy [--yes]               delete the whole namespace (data included)
  msrkit ui [--port N] [--no-browser]  local web console (http://127.0.0.1:8765)
  msrkit version

Global option: -n <namespace>  (default: $MSRKIT_NAMESPACE, else msr-poc; deploy uses the profile's NAMESPACE)
Requires: oc (logged in), and podman or docker for 'deploy'.";

fn main() {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut ns: Option<String> = std::env::var("MSRKIT_NAMESPACE").ok().filter(|s| !s.is_empty());
    let mut ns_flag: Option<String> = None;
    let mut args: Vec<String> = vec![];
    let mut it = raw.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-n" | "--namespace" => {
                ns_flag = it.next();
            }
            "-h" | "--help" | "help" => {
                println!("{USAGE}");
                return;
            }
            _ => args.push(a),
        }
    }
    if ns_flag.is_some() {
        ns = ns_flag.clone();
    }
    let ns_val = ns.unwrap_or_else(|| "msr-poc".into());
    if let Err(e) = run(&args, &ns_val, ns_flag.as_deref()) {
        if std::io::IsTerminal::is_terminal(&std::io::stderr()) && std::env::var_os("NO_COLOR").is_none() {
            eprintln!("\x1b[31mERROR: {e}\x1b[0m");
        } else {
            eprintln!("ERROR: {e}");
        }
        std::process::exit(1);
    }
}

fn run(args: &[String], ns: &str, ns_flag: Option<&str>) -> util::Res<()> {
    let Some(cmd) = args.first() else {
        println!("{USAGE}");
        std::process::exit(1);
    };
    let rest = &args[1..];
    let has = |f: &str| rest.iter().any(|a| a == f);
    let first = || rest.iter().find(|a| !a.starts_with('-')).cloned();
    if !util::valid_name(ns) {
        return Err(format!("invalid namespace: {ns}"));
    }
    match cmd.as_str() {
        "init" => ops::init(&PathBuf::from(first().ok_or("usage: msrkit init <dir>")?)),
        "deploy" => deploy::deploy(&PathBuf::from(first().ok_or("usage: msrkit deploy <profile-dir>")?), ns_flag),
        "status" => ops::status(ns),
        "urls" => {
            util::need_login()?;
            ops::print_urls(ns)
        }
        "credentials" => ops::credentials(ns, has("--show")),
        "env" => ops::env(ns, rest),
        "secret" => ops::secret_set(ns, rest),
        "logs" => ops::logs(ns, &first().unwrap_or_else(|| "msr".into()), has("-f") || has("--follow")),
        "restart" => ops::restart(ns, &first().unwrap_or_else(|| "msr".into())),
        "grant" | "revoke" => {
            let opt = |f: &str| rest.iter().position(|a| a == f).and_then(|i| rest.get(i + 1)).cloned();
            let g = if let Some(sa) = opt("--service-account") {
                ops::Grantee::ServiceAccount(sa)
            } else {
                let u = rest.iter().find(|a| !a.starts_with('-')).cloned();
                ops::Grantee::User(u.ok_or("usage: msrkit grant|revoke <openshift-user> | --service-account <name> [--kubeconfig <file>]")?)
            };
            if cmd.as_str() == "grant" {
                ops::grant(ns, &g, opt("--kubeconfig").map(PathBuf::from).as_deref())
            } else {
                ops::revoke(ns, &g)
            }
        }
        "destroy" => ops::destroy(ns, has("--yes")),
        "ui" => {
            let mut port = std::env::var("MSRKIT_UI_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(8765u16);
            if let Some(i) = rest.iter().position(|a| a == "--port") {
                port = rest.get(i + 1).and_then(|p| p.parse().ok()).ok_or("--port expects a number")?;
            }
            ui::serve(port, !has("--no-browser"))
        }
        "version" | "--version" | "-V" => {
            println!("msrkit {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => Err(format!("unknown command '{other}' (see: msrkit --help)")),
    }
}
