#!/usr/bin/env python3
"""msrkit ui - local web console for msrkit.

Serves a single page on 127.0.0.1 and drives the same `msrkit` and `oc` commands as the CLI,
with the user's own oc session. No third-party dependency (Python 3.8+).

Security: listens on loopback only; every API call must carry the random session token printed
at start-up (protects against other local users' browsers, CSRF and DNS rebinding).
"""
import argparse
import io
import json
import os
import re
import secrets
import shutil
import ssl
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
import uuid
import zipfile
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

KIT_DIR = Path(__file__).resolve().parent.parent
MSRKIT = str(KIT_DIR / "msrkit")
UI_DIR = Path(__file__).resolve().parent
PROFILES_ROOT = Path(os.environ.get("MSRKIT_PROFILES", KIT_DIR / "profiles"))
CONFIG_FILE = Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "msrkit" / "ui.json"
ANSI = re.compile(r"\x1b\[[0-9;]*m")
NAME_RE = re.compile(r"^[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?$")
KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
COMPONENTS = ["msr", "kafka", "kafka-ui", "postgres", "otel-collector", "prometheus", "tempo", "grafana"]
EDITABLE_FILES = ["profile.env", "msr.env", "secrets.env", "application.properties", "kafka-topics.txt"]
TOKEN = secrets.token_urlsafe(24)
JOBS = {}
JOBS_LOCK = threading.Lock()


class ApiError(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status = status


# --------------------------------------------------------------------------- helpers
def run(cmd, timeout=60, check=True, stdin=None):
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, input=stdin)
    except FileNotFoundError:
        raise ApiError(500, f"command not found: {cmd[0]}")
    except subprocess.TimeoutExpired:
        raise ApiError(504, f"timeout: {' '.join(cmd[:3])}")
    if check and p.returncode != 0:
        raise ApiError(502, (p.stderr or p.stdout).strip()[-800:] or f"{cmd[0]} failed")
    return p


def oc(*args, ns=None, timeout=60, check=True):
    cmd = ["oc"] + (["-n", ns] if ns else []) + list(args)
    return run(cmd, timeout=timeout, check=check)


def oc_json(*args, ns=None):
    return json.loads(oc(*args, "-o", "json", ns=ns).stdout or "{}")


def check_ns(ns):
    if not ns or not NAME_RE.match(ns):
        raise ApiError(400, "invalid namespace")
    return ns


def load_config():
    try:
        return json.loads(CONFIG_FILE.read_text())
    except (OSError, ValueError):
        return {"profiles": []}


def save_config(cfg):
    CONFIG_FILE.parent.mkdir(parents=True, exist_ok=True)
    CONFIG_FILE.write_text(json.dumps(cfg, indent=2))


def parse_env_text(text):
    out = {}
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        k = k.strip()
        v = v.strip()
        if len(v) >= 2 and v[0] == v[-1] and v[0] in "\"'":
            v = v[1:-1]
        out[k] = v
    return out


def profile_paths():
    paths = []
    if PROFILES_ROOT.is_dir():
        paths += [p for p in sorted(PROFILES_ROOT.iterdir()) if (p / "profile.env").is_file()]
    for p in load_config().get("profiles", []):
        pp = Path(p)
        if (pp / "profile.env").is_file() and pp not in paths:
            paths.append(pp)
    return paths


def find_profile(pid):
    for p in profile_paths():
        if str(p) == pid:
            return p
    raise ApiError(404, "unknown profile")


def describe_profile(p):
    env = parse_env_text((p / "profile.env").read_text(errors="replace"))
    pk = p / "packages"
    packages = sorted(d.name for d in pk.iterdir() if d.is_dir()) if pk.is_dir() else []
    comps = env.get("COMPONENTS", "kafka postgres observability").split()
    return {
        "id": str(p), "name": p.name, "path": str(p),
        "namespace": env.get("NAMESPACE", "msr-poc"),
        "baseImage": env.get("MSR_BASE_IMAGE", ""),
        "components": comps, "packages": packages,
        "files": {f: (p / f).is_file() for f in EDITABLE_FILES},
        "hook": (p / "hooks" / "post-deploy.sh").is_file(),
    }


def safe_extract_packages(data, dest):
    """Extracts a zip of packages into dest; accepts packages at the root or under packages/."""
    try:
        zf = zipfile.ZipFile(io.BytesIO(data))
    except zipfile.BadZipFile:
        raise ApiError(400, "not a zip file")
    names = [n for n in zf.namelist() if not n.endswith("/")]
    prefix = "packages/" if names and all(n.startswith("packages/") for n in names) else ""
    root = dest.resolve()
    count = 0
    for info in zf.infolist():
        name = info.filename[len(prefix):] if prefix else info.filename
        if not name or name.startswith("__MACOSX"):
            continue
        target = (dest / name).resolve()
        if root not in target.parents and target != root:
            raise ApiError(400, f"unsafe path in zip: {info.filename}")
        if info.is_dir():
            target.mkdir(parents=True, exist_ok=True)
            continue
        target.parent.mkdir(parents=True, exist_ok=True)
        with zf.open(info) as src, open(target, "wb") as out:
            shutil.copyfileobj(src, out)
        count += 1
    return count


# --------------------------------------------------------------------------- jobs
class Job:
    STEP = re.compile(r"^\[\d\d:\d\d:\d\d\] (\d+)/(\d+) (.*)$")

    def __init__(self, title, cmd):
        self.id = uuid.uuid4().hex[:12]
        self.title = title
        self.cmd = cmd
        self.lines = []
        self.state = "running"
        self.code = None
        self.step = None
        self.started = time.time()
        self.cond = threading.Condition()
        threading.Thread(target=self._run, daemon=True).start()

    def _add(self, line):
        with self.cond:
            self.lines.append(line)
            m = self.STEP.match(line)
            if m:
                self.step = {"n": int(m.group(1)), "of": int(m.group(2)), "label": m.group(3)}
            self.cond.notify_all()

    def _run(self):
        try:
            p = subprocess.Popen(self.cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                 stdin=subprocess.DEVNULL, text=True, bufsize=1,
                                 env={**os.environ, "TERM": "dumb"})
            for raw in p.stdout:
                line = ANSI.sub("", raw.rstrip("\n"))
                if line.strip():
                    self._add(line)
            self.code = p.wait()
        except Exception as e:  # noqa: BLE001
            self._add(f"ERROR: {e}")
            self.code = 1
        with self.cond:
            self.state = "succeeded" if self.code == 0 else "failed"
            self.cond.notify_all()

    def summary(self):
        return {"id": self.id, "title": self.title, "state": self.state, "code": self.code,
                "step": self.step, "lines": len(self.lines), "started": self.started}


def start_job(title, args):
    with JOBS_LOCK:
        busy = [j for j in JOBS.values() if j.state == "running"]
        if busy:
            raise ApiError(409, f"'{busy[0].title}' is still running")
        job = Job(title, [MSRKIT] + args)
        JOBS[job.id] = job
    return job


# --------------------------------------------------------------------------- API
def api_session(q, body):
    who = oc("whoami", check=False, timeout=20)
    if who.returncode != 0:
        return {"loggedIn": False, "kit": str(KIT_DIR)}
    server = oc("whoami", "--show-server", check=False).stdout.strip()
    console = oc("whoami", "--show-console", check=False).stdout.strip()
    return {"loggedIn": True, "user": who.stdout.strip(), "server": server, "console": console,
            "kit": str(KIT_DIR)}


def api_login(q, body):
    cmdline = (body.get("command") or "").strip()
    token = re.search(r"--token[= ](\S+)", cmdline)
    server = re.search(r"--server[= ](\S+)", cmdline)
    if not token or not server:
        raise ApiError(400, "paste the full 'oc login --token=... --server=...' command")
    if not re.match(r"^https://[A-Za-z0-9.\-:]+/?$", server.group(1)):
        raise ApiError(400, "unexpected server URL")
    args = ["login", f"--token={token.group(1)}", f"--server={server.group(1)}"]
    if "--insecure-skip-tls-verify" in cmdline:
        args.append("--insecure-skip-tls-verify=true")
    p = oc(*args, check=False, timeout=60)
    if p.returncode != 0:
        msg = (p.stderr or p.stdout).strip()
        msg = msg.replace(token.group(1), "***")
        raise ApiError(401, msg[-600:])
    return api_session(q, body)


def api_namespaces(q, body):
    p = oc("get", "deploy", "-A", "-l", "app.kubernetes.io/part-of=msr-kit", "-o",
           "jsonpath={range .items[*]}{.metadata.namespace}{'\\n'}{end}", check=False, timeout=30)
    if p.returncode == 0:
        names = sorted(set(filter(None, p.stdout.split())))
    else:  # no cluster-wide rights: look at the projects we can see
        names = []
        for ns in oc("get", "projects", "-o", "name", check=False).stdout.split():
            ns = ns.split("/")[-1]
            if oc("get", "deploy", "msr", ns=ns, check=False, timeout=15).returncode == 0:
                names.append(ns)
    return {"namespaces": names}


def pod_state(pod):
    st = pod.get("status", {})
    if pod["metadata"].get("deletionTimestamp"):
        return "terminating"
    if st.get("phase") == "Succeeded":
        return "completed"
    for cs in st.get("containerStatuses", []) or []:
        w = (cs.get("state") or {}).get("waiting")
        if w and w.get("reason") in ("CrashLoopBackOff", "ImagePullBackOff", "ErrImagePull",
                                     "CreateContainerConfigError", "InvalidImageName"):
            return "error:" + w["reason"]
    ready = all(cs.get("ready") for cs in st.get("containerStatuses", []) or [{}])
    return "ready" if st.get("phase") == "Running" and ready else "starting"


def api_status(q, body):
    ns = check_ns(q.get("ns"))
    deps = oc_json("get", "deploy", "-l", "app.kubernetes.io/part-of=msr-kit", ns=ns).get("items", [])
    pods = oc_json("get", "pods", ns=ns).get("items", [])
    routes = oc_json("get", "routes", ns=ns).get("items", [])
    comps = {}
    for d in deps:
        name = d["metadata"]["name"]
        sp, st = d.get("spec", {}), d.get("status", {})
        mine = [p for p in pods if p["metadata"].get("labels", {}).get("app") == name]
        states = [pod_state(p) for p in mine]
        restarts = sum(cs.get("restartCount", 0) for p in mine
                       for cs in p.get("status", {}).get("containerStatuses", []) or [])
        if sp.get("replicas", 1) == 0:
            state = "stopped"
        elif any(s.startswith("error") for s in states):
            state = next(s for s in states if s.startswith("error"))
        elif st.get("readyReplicas", 0) >= sp.get("replicas", 1) and "starting" not in states:
            state = "ready"
        else:
            state = "starting"
        image = sp["template"]["spec"]["containers"][0]["image"]
        comps[name] = {"state": state, "restarts": restarts, "image": image.split("/")[-1]}
    urls = {}
    for r in routes:
        host = r["spec"].get("host")
        if host:
            urls[r["metadata"]["name"]] = "https://" + host + "/"
    health = None
    if "msr" in urls:
        try:
            ctx = ssl.create_default_context()
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
            with urllib.request.urlopen(urls["msr"] + "health", timeout=8, context=ctx) as r:
                health = r.status
        except urllib.error.HTTPError as e:
            health = e.code
        except Exception:  # noqa: BLE001
            health = 0
    allowed = None
    for r in routes:
        allowed = allowed or r["metadata"].get("annotations", {}).get("haproxy.router.openshift.io/ip_whitelist")
    return {"namespace": ns, "components": comps, "urls": urls, "msrHealth": health,
            "allowedCidrs": allowed}


def api_credentials(q, body):
    ns = check_ns(q.get("ns"))
    data = oc_json("get", "secret", "msr-secrets", ns=ns).get("data", {})
    import base64
    reveal = q.get("reveal")
    out = []
    for k in sorted(data):
        v = base64.b64decode(data[k]).decode(errors="replace")
        out.append({"key": k, "value": v if reveal == k else None, "length": len(v)})
    return {"credentials": out, "users": {"MSR_ADMIN_PASSWORD": "MSR · Administrator",
                                          "TOOLS_ADMIN_PASSWORD": "Grafana, Kafka UI · admin",
                                          "DB_PASSWORD": "PostgreSQL"}}


def api_env(q, body):
    ns = check_ns(q.get("ns"))
    data = oc_json("get", "configmap", "msr-env", ns=ns).get("data", {}) or {}
    return {"env": [{"key": k, "value": data[k]} for k in sorted(data)]}


def api_env_apply(q, body):
    ns = check_ns(body.get("ns"))
    sets = body.get("set") or {}
    unset = body.get("unset") or []
    for k in list(sets) + list(unset):
        if not KEY_RE.match(k):
            raise ApiError(400, f"invalid key: {k}")
    if not sets and not unset:
        raise ApiError(400, "nothing to change")
    if unset:  # remove first, without restart, then let the set (or a restart) do the rollout
        oc("set", "data", "configmap/msr-env", *[f"{k}-" for k in unset], ns=ns)
    if sets:
        job = start_job("Apply endpoints", ["env", "-n", ns] + [f"{k}={v}" for k, v in sets.items()])
    else:
        job = start_job("Restart MSR", ["restart", "msr", "-n", ns])
    return job.summary()


def api_secret_apply(q, body):
    ns = check_ns(body.get("ns"))
    sets = body.get("set") or {}
    if not sets:
        raise ApiError(400, "nothing to change")
    for k, v in sets.items():
        if not KEY_RE.match(k) or not v:
            raise ApiError(400, f"invalid secret: {k}")
    return start_job("Update secrets", ["secret", "-n", ns] + [f"{k}={v}" for k, v in sets.items()]).summary()


def api_restart(q, body):
    ns = check_ns(body.get("ns"))
    comp = body.get("component", "msr")
    if comp not in COMPONENTS:
        raise ApiError(400, "unknown component")
    return start_job(f"Restart {comp}", ["restart", comp, "-n", ns]).summary()


def api_logs(q, body):
    ns = check_ns(q.get("ns"))
    comp = q.get("component", "msr")
    if comp not in COMPONENTS:
        raise ApiError(400, "unknown component")
    p = oc("logs", f"deploy/{comp}", "--tail=400", "--all-containers=true", ns=ns, check=False, timeout=30)
    return {"text": ANSI.sub("", p.stdout or p.stderr)}


def api_destroy(q, body):
    ns = check_ns(body.get("ns"))
    if body.get("confirm") != ns:
        raise ApiError(400, "type the namespace name to confirm")
    return start_job(f"Destroy {ns}", ["destroy", "--yes", "-n", ns]).summary()


def api_profiles(q, body):
    return {"root": str(PROFILES_ROOT), "profiles": [describe_profile(p) for p in profile_paths()]}


def api_profile_add(q, body):
    p = Path(os.path.expanduser(body.get("path", ""))).resolve()
    if not (p / "profile.env").is_file():
        raise ApiError(400, f"no profile.env in {p}")
    cfg = load_config()
    if str(p) not in cfg["profiles"]:
        cfg["profiles"].append(str(p))
        save_config(cfg)
    return describe_profile(p)


def api_profile_create(q, body):
    name = body.get("name", "")
    if not NAME_RE.match(name):
        raise ApiError(400, "name: lowercase letters, digits and dashes")
    ns = check_ns(body.get("namespace") or name)
    base = (body.get("baseImage") or "").strip()
    if not base or any(c in base for c in " \"'$`\\"):
        raise ApiError(400, "MSR base image is required")
    comps = [c for c in body.get("components", []) if c in ("kafka", "postgres", "observability")]
    db_name = body.get("dbName") or "app"
    db_user = body.get("dbUser") or "app"
    for v in (db_name, db_user):
        if not re.match(r"^[a-z_][a-z0-9_]{0,62}$", v):
            raise ApiError(400, "database and user names: lowercase letters, digits, underscores")
    cidrs = (body.get("allowedCidrs") or "").strip()
    if cidrs and not re.match(r"^[0-9./ :a-fA-F]+$", cidrs):
        raise ApiError(400, "allowed CIDRs: space-separated ranges")
    dest = PROFILES_ROOT / name
    if dest.exists():
        raise ApiError(409, f"{dest} already exists")
    example = KIT_DIR / "examples" / "minimal"
    shutil.copytree(example, dest)
    (dest / "hooks" / "post-deploy.sh.example").unlink(missing_ok=True)
    (dest / "secrets.env.example").unlink(missing_ok=True)
    lines = [
        "# msr-openshift-kit profile (created by msrkit ui)",
        f"NAMESPACE={ns}", f"MSR_BASE_IMAGE={base}",
        f"MSR_RUN_AS={int(body.get('runAs') or 1724)}",
        f"MSR_MEMORY_LIMIT={body.get('memoryLimit') or '3Gi'}",
        f'COMPONENTS="{" ".join(comps)}"', f"DB_NAME={db_name}", f"DB_USER={db_user}",
    ]
    if cidrs:
        lines.append(f'ROUTE_ALLOWED_CIDRS="{cidrs}"')
    (dest / "profile.env").write_text("\n".join(lines) + "\n")
    for fname, key in (("msr.env", "msrEnv"), ("secrets.env", "secrets"), ("kafka-topics.txt", "topics"),
                       ("application.properties", "properties")):
        if body.get(key) is not None:
            (dest / fname).write_text(body[key].rstrip() + "\n")
    if "postgres" not in comps:
        shutil.rmtree(dest / "db", ignore_errors=True)
    src = (body.get("packagesPath") or "").strip()
    if src:
        sp = Path(os.path.expanduser(src))
        if not sp.is_dir():
            raise ApiError(400, f"packages folder not found: {sp}")
        for d in sp.iterdir():
            if d.is_dir():
                shutil.copytree(d, dest / "packages" / d.name, dirs_exist_ok=True)
    return describe_profile(dest)


def api_profile_file(q, body):
    p = find_profile(q.get("id") or body.get("id"))
    fname = q.get("file") or body.get("file")
    if fname not in EDITABLE_FILES:
        raise ApiError(400, "file not editable")
    f = p / fname
    if body.get("content") is not None:
        f.write_text(body["content"].rstrip() + "\n")
        if fname == "secrets.env":
            f.chmod(0o600)
    return {"file": fname, "content": f.read_text(errors="replace") if f.is_file() else ""}


def api_profile_packages_upload(q, body, raw):
    p = find_profile(q.get("id"))
    n = safe_extract_packages(raw, p / "packages")
    return {"files": n, "profile": describe_profile(p)}


def api_profile_package_delete(q, body):
    p = find_profile(body.get("id"))
    name = body.get("package", "")
    target = (p / "packages" / name)
    if not name or "/" in name or name.startswith(".") or not target.is_dir():
        raise ApiError(400, "unknown package")
    shutil.rmtree(target)
    return describe_profile(p)


def api_deploy(q, body):
    p = find_profile(body.get("id"))
    return start_job(f"Deploy {p.name}", ["deploy", str(p)]).summary()


def api_images(q, body):
    seen = []
    for tool in ("podman", "docker"):
        if shutil.which(tool):
            r = run([tool, "images", "--format", "{{.Repository}}:{{.Tag}}"], check=False, timeout=20)
            for img in r.stdout.split():
                if "<none>" in img or "msr-app" in img:
                    continue
                img = img.replace("docker.io/", "")
                if img not in seen and re.search(r"msr|microservicesruntime|webmethods|integrationserver", img, re.I):
                    seen.append(img)
    return {"images": seen}


def api_jobs(q, body):
    with JOBS_LOCK:
        return {"jobs": [j.summary() for j in sorted(JOBS.values(), key=lambda j: -j.started)][:10]}


ROUTES = {
    ("GET", "/api/session"): api_session,
    ("POST", "/api/login"): api_login,
    ("GET", "/api/namespaces"): api_namespaces,
    ("GET", "/api/status"): api_status,
    ("GET", "/api/credentials"): api_credentials,
    ("GET", "/api/env"): api_env,
    ("POST", "/api/env"): api_env_apply,
    ("POST", "/api/secret"): api_secret_apply,
    ("POST", "/api/restart"): api_restart,
    ("GET", "/api/logs"): api_logs,
    ("POST", "/api/destroy"): api_destroy,
    ("GET", "/api/profiles"): api_profiles,
    ("POST", "/api/profiles"): api_profile_create,
    ("POST", "/api/profiles/add"): api_profile_add,
    ("GET", "/api/profiles/file"): api_profile_file,
    ("POST", "/api/profiles/file"): api_profile_file,
    ("POST", "/api/profiles/package/delete"): api_profile_package_delete,
    ("POST", "/api/deploy"): api_deploy,
    ("GET", "/api/images"): api_images,
    ("GET", "/api/jobs"): api_jobs,
}


class Handler(BaseHTTPRequestHandler):
    server_version = "msrkit-ui"

    def log_message(self, fmt, *args):
        if os.environ.get("MSRKIT_UI_DEBUG"):
            sys.stderr.write("%s - %s\n" % (self.address_string(), fmt % args))

    def _send(self, status, payload, ctype="application/json"):
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "no-referrer")
        self.end_headers()
        self.wfile.write(data)

    def _host_ok(self):
        host = (self.headers.get("Host") or "").rsplit(":", 1)[0]
        return host in ("127.0.0.1", "localhost", "[::1]")

    def _auth_ok(self, q):
        t = self.headers.get("X-Msrkit-Token") or q.get("token")
        return t is not None and secrets.compare_digest(t, TOKEN)

    def _dispatch(self, method):
        url = urlparse(self.path)
        q = {k: v[0] for k, v in parse_qs(url.query).items()}
        if not self._host_ok():
            return self._send(403, {"error": "forbidden host"})
        if url.path in ("/", "/index.html"):
            html = (UI_DIR / "index.html").read_bytes()
            return self._send(200, html, "text/html; charset=utf-8")
        if not url.path.startswith("/api/"):
            return self._send(404, {"error": "not found"})
        if not self._auth_ok(q):
            return self._send(401, {"error": "missing or wrong session token: open the URL printed by 'msrkit ui'"})
        try:
            if url.path.startswith("/api/jobs/") and url.path.endswith("/stream"):
                return self._stream(url.path.split("/")[3])
            length = int(self.headers.get("Content-Length") or 0)
            raw = self.rfile.read(length) if length else b""
            if method == "POST" and url.path == "/api/profiles/packages":
                return self._send(200, api_profile_packages_upload(q, {}, raw))
            fn = ROUTES.get((method, url.path))
            if not fn:
                return self._send(404, {"error": "not found"})
            body = json.loads(raw or b"{}") if method == "POST" else {}
            return self._send(200, fn(q, body))
        except ApiError as e:
            return self._send(e.status, {"error": str(e)})
        except Exception as e:  # noqa: BLE001
            return self._send(500, {"error": f"{type(e).__name__}: {e}"})

    def _stream(self, job_id):
        job = JOBS.get(job_id)
        if not job:
            return self._send(404, {"error": "unknown job"})
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        sent = 0
        try:
            while True:
                with job.cond:
                    if sent >= len(job.lines) and job.state == "running":
                        job.cond.wait(timeout=15)
                    new = job.lines[sent:]
                    state = job.state
                for line in new:
                    self.wfile.write(f"event: line\ndata: {json.dumps(line)}\n\n".encode())
                sent += len(new)
                self.wfile.write(f"event: status\ndata: {json.dumps(job.summary())}\n\n".encode())
                self.wfile.flush()
                if state != "running" and sent >= len(job.lines):
                    return
        except (BrokenPipeError, ConnectionResetError):
            return

    def do_GET(self):
        self._dispatch("GET")

    def do_POST(self):
        self._dispatch("POST")


def open_browser(url):
    for cmd in (["wslview", url], ["cmd.exe", "/c", "start", "", url.replace("&", "^&")],
                ["xdg-open", url], ["open", url]):
        if shutil.which(cmd[0]):
            try:
                subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                return
            except OSError:
                continue


def main():
    ap = argparse.ArgumentParser(prog="msrkit ui", description="local web console for msrkit")
    ap.add_argument("--port", type=int, default=int(os.environ.get("MSRKIT_UI_PORT", 8765)))
    ap.add_argument("--no-browser", action="store_true")
    a = ap.parse_args()
    if not shutil.which("oc"):
        sys.exit("the 'oc' CLI is required")
    srv = ThreadingHTTPServer(("127.0.0.1", a.port), Handler)
    srv.daemon_threads = True
    url = f"http://127.0.0.1:{a.port}/?token={TOKEN}"
    print(f"msrkit ui running - open: {url}\n(Ctrl+C to stop)", flush=True)
    if not a.no_browser:
        open_browser(url)
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        print("\nstopped")


if __name__ == "__main__":
    main()
