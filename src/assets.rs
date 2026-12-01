//! Files embedded in the binary: manifests, observability configuration, image recipe,
//! example profile and the web console. The repository folders stay the source of truth.

pub const MANIFEST_MSR: &str = include_str!("../manifests/msr.yaml");
pub const MANIFEST_KAFKA: &str = include_str!("../manifests/kafka.yaml");
pub const MANIFEST_POSTGRES: &str = include_str!("../manifests/postgres.yaml");
pub const MANIFEST_OBSERVABILITY: &str = include_str!("../manifests/observability.yaml");

pub const DOCKERFILE: &str = include_str!("../images/Dockerfile");
pub const BASE_PROPERTIES: &str = include_str!("../config/msr/base.properties");

pub const OTELCOL: &str = include_str!("../config/observability/otelcol.yaml");
pub const TEMPO: &str = include_str!("../config/observability/tempo.yaml");
pub const PROMETHEUS: &str = include_str!("../config/observability/prometheus.yml");
pub const GRAFANA_DATASOURCES: &str = include_str!("../config/observability/grafana/provisioning/datasources/datasources.yaml");
pub const GRAFANA_PROVIDER: &str = include_str!("../config/observability/grafana/provisioning/dashboards/dashboards.yaml");
pub const GRAFANA_DASHBOARD: &str = include_str!("../config/observability/grafana/dashboards/msr-technical.json");

pub const INDEX_HTML: &str = include_str!("../ui/index.html");

/// Example profile written by `msrkit init` and by the console's "New PoC" form.
pub const EXAMPLE_PROFILE: &[(&str, &str)] = &[
    ("profile.env", include_str!("../examples/minimal/profile.env")),
    ("msr.env", include_str!("../examples/minimal/msr.env")),
    ("secrets.env.example", include_str!("../examples/minimal/secrets.env.example")),
    ("application.properties", include_str!("../examples/minimal/application.properties")),
    ("kafka-topics.txt", include_str!("../examples/minimal/kafka-topics.txt")),
    ("db/01-schema.sql", include_str!("../examples/minimal/db/01-schema.sql")),
    ("hooks/post-deploy.sh.example", include_str!("../examples/minimal/hooks/post-deploy.sh.example")),
    ("packages/.gitkeep", include_str!("../examples/minimal/packages/.gitkeep")),
    ("data/.gitkeep", include_str!("../examples/minimal/data/.gitkeep")),
];

pub fn write_example(dest: &std::path::Path) -> std::io::Result<()> {
    for (rel, content) in EXAMPLE_PROFILE {
        let p = dest.join(rel);
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(p, content)?;
    }
    Ok(())
}
