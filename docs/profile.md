# Profile reference

A profile is a folder that describes one deployment. `msrkit deploy <folder>` reads it. Only
`profile.env` is required. Create one with `msrkit init <dir>`, which writes [`examples/minimal`](../examples/minimal).

## profile.env

`KEY=VALUE` lines, in the same format as `msr.env` below. It is read as data and never executed, so
it has no shell expansion and no inline comments.

| Variable | Default | Meaning |
|---|---|---|
| `NAMESPACE` | `msr-poc` | OpenShift project, created if missing. |
| `MSR_BASE_IMAGE` | (required) | MSR image to build from. It must be in your local podman or docker engine, or pullable by it. With podman, an image that exists only in docker is copied over automatically. |
| `MSR_RUN_AS` | `1724` | UID the base image runs as (IBM MSR images use 1724). |
| `MSR_MEMORY_LIMIT` | `3Gi` | Memory limit of the MSR container. Keep `JAVA_MAX_MEM` below it. |
| `COMPONENTS` | `kafka postgres observability` | Optional components. Set `COMPONENTS=""` for MSR alone. |
| `DB_NAME`, `DB_USER` | `app` | PostgreSQL database and user created on first start. |
| `STORAGE_CLASS` | cluster default | Storage class of the persistent volumes. |
| `ROUTE_ALLOWED_CIDRS` | open | Space-separated source CIDRs allowed on every route. |
| `IMAGE_REGISTRY` | cluster registry | External registry to push the MSR image to, for example `quay.io/myorg`. Log in to it first. The cluster must be able to pull from it. |
| `CONTAINER_TOOL` | podman if installed | `podman` or `docker`. |
| `TZ_NAME` | `UTC` | Time zone of MSR. |

## packages/

One folder per MSR package, in the same layout as `IntegrationServer/packages`. They are copied
into the image, so a package change means running `msrkit deploy` again. Only folders are
copied; loose files are ignored.

## application.properties

[MSR configuration variables](https://www.ibm.com/docs/en/webmethods-integration/wm-microservices-runtime),
loaded at every start through `SAG_IS_CONFIG_PROPERTIES`. They are merged after the kit's
[`config/msr/base.properties`](../config/msr/base.properties), which sets the Administrator
password from the generated secret.

Reference environment variables with `$env{NAME}`. To get the keys your packages need, generate
the template from a running server, either with the `wm.server.configurationvariables:getTemplate`
service or from the admin UI.

## msr.env

`KEY=VALUE` lines, one per line. Comments and blank lines are ignored, and surrounding quotes are
removed. They become environment variables of the MSR container, through the `msr-env`
ConfigMap.

The kit sets these defaults only when a key is missing:

| Key | Default |
|---|---|
| `KAFKA_BOOTSTRAP_SERVERS` | `kafka:19092` |
| `DB_HOST` | `postgres` |
| `DB_PORT` | `5432` |
| `DB_NAME`, `DB_USER` | from `profile.env` |
| `JAVA_MIN_MEM` | `512M` |
| `JAVA_MAX_MEM` | `2048M` |
| `TZ` | `TZ_NAME` |

Precedence: the kit defaults come first. The profile's `msr.env` is applied on every deploy and
overrides them. Keys set with `msrkit env` that are not in `msr.env` survive later deploys.
Keys in the delegated `msr-user-env` and `msr-user-secrets` objects (`msrkit env --overrides`,
`msrkit secret --overrides`) win over all of the above, and deploys never change them.

## secrets.env

Same format as `msr.env`. Never commit this file; it is in `.gitignore`. Its keys are added to
the `msr-secrets` secret the first time a deploy sees them, and MSR (and Grafana) get them as
environment variables. A deploy never overwrites an existing key: change one with
`msrkit secret KEY=VALUE`, or with `KEY=-` to type the value on stdin.

A value of `@NAME` copies a generated password:

| Generated password | Used by |
|---|---|
| `MSR_ADMIN_PASSWORD` | the MSR Administrator user, and the metrics scrape |
| `DB_PASSWORD` | the PostgreSQL user |
| `TOOLS_ADMIN_PASSWORD` | Grafana and Kafka UI `admin` |

For example, `MY_DB_PASSWORD=@DB_PASSWORD` gives your package's JDBC connection the database
password under the name it already expects.

## kafka-topics.txt

One topic per line, `name` or `name:partitions` (default 3). The replication factor is 1, since
Kafka runs as a single node. Topics are created with `--if-not-exists` on every deploy. Topic
auto-creation is disabled, so list every topic your packages use.

## db/

`*.sql`, `*.sql.gz` and `*.sh` files, run in name order by the PostgreSQL image's
`docker-entrypoint-initdb.d` mechanism, as `DB_USER` on `DB_NAME`, **only when the volume is
empty**. A dump can create other databases (`CREATE DATABASE x; \connect x`). The total size must
stay under 1 MB compressed, because the files travel in a ConfigMap. Load bigger datasets from a
hook.

To re-run the scripts, delete the volume: `oc -n <ns> delete deploy/postgres pvc/postgres-data`,
then `msrkit deploy` again.

## data/

Files copied **once** into MSR's persistent `/data` volume (2 Gi), for example the folders used by
file-polling ports. Files that already exist are not overwritten.

## grafana/

`grafana/dashboards/*.json` and `grafana/datasources/*.yaml` are added to the kit's Prometheus and
Tempo data sources and to its generic **MSR - technical monitoring** dashboard. Data sources can
read secrets as `$NAME`, for example a PostgreSQL data source with
`secureJsonData: {password: $DB_PASSWORD}` and `url: postgres:5432`.

## hooks/post-deploy.sh

An executable that runs at the end of each deploy with `NAMESPACE` and `PROFILE_DIR` set, and `oc`
logged in. On Windows it is run with `bash` (Git Bash or WSL). Use it for readiness checks that depend on your packages, smoke tests,
or seeding configuration tables. It must be idempotent.
