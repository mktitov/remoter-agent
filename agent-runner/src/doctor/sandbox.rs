use std::path::{Path, PathBuf};

use crate::client::DiagnosticAction;
use crate::config::{Config, ExecutionMode};
use crate::container::{self, DoctorContainer};
use crate::workspace::{BwrapExec, ContainerExec, DoctorBwrap, ExecEnv};

pub struct DoctorRuntime {
    pub exec: ExecEnv,
    container: Option<DoctorContainer>,
}

impl DoctorRuntime {
    pub async fn teardown(self) -> anyhow::Result<()> {
        if let Some(container) = self.container {
            container
                .teardown()
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
pub struct WriteScope {
    pub writable_paths: Vec<PathBuf>,
}

impl WriteScope {
    pub fn validate(config: &Config, action: &DiagnosticAction) -> anyhow::Result<Self> {
        if !config.doctor.write_enabled {
            anyhow::bail!("Doctor write is disabled by configuration");
        }
        if config.execution.mode == ExecutionMode::Host {
            anyhow::bail!("Doctor host write is forbidden; use execution.mode = \"bwrap\" or \"container\"");
        }
        let read_only_paths = protected_paths(config)?;
        let roots = config
            .doctor
            .allowed_write_roots
            .iter()
            .map(|root| {
                root.canonicalize().map_err(|error| {
                    anyhow::anyhow!("cannot canonicalize Doctor write root {}: {error}", root.display())
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let mut writable_paths = Vec::new();
        for raw in &action.writable_paths {
            let path = PathBuf::from(raw);
            if !path.is_absolute() {
                anyhow::bail!("approved Doctor path {raw:?} is not absolute");
            }
            let canonical = canonical_target(&path)?;
            if !roots.iter().any(|root| canonical.starts_with(root)) {
                anyhow::bail!(
                    "approved Doctor path {} is outside allowed_write_roots",
                    canonical.display()
                );
            }
            reject_read_only_overlap(&canonical, &read_only_paths)?;
            if !canonical.exists() {
                std::fs::create_dir_all(&canonical)?;
            }
            writable_paths.push(canonical);
        }
        writable_paths.sort();
        writable_paths.dedup();
        Ok(Self { writable_paths })
    }
}

fn protected_paths(config: &Config) -> anyhow::Result<Vec<PathBuf>> {
    let mut paths = vec![config.doctor.source_dir.canonicalize().map_err(|error| {
        anyhow::anyhow!(
            "cannot canonicalize doctor.source_dir {}: {error}",
            config.doctor.source_dir.display()
        )
    })?];
    if config.driver.kind == "kimi-acp" || config.driver.kimi_config.exists() {
        paths.push(config.driver.kimi_config.canonicalize().map_err(|error| {
            anyhow::anyhow!(
                "cannot canonicalize driver.kimi_config {}: {error}",
                config.driver.kimi_config.display()
            )
        })?);
    }
    for path in &config.doctor.read_only_paths {
        paths.push(path.canonicalize().map_err(|error| {
            anyhow::anyhow!(
                "cannot canonicalize doctor.read_only_paths entry {}: {error}",
                path.display()
            )
        })?);
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn reject_read_only_overlap(writable: &Path, read_only_paths: &[PathBuf]) -> anyhow::Result<()> {
    if let Some(read_only) = read_only_paths
        .iter()
        .find(|read_only| writable.starts_with(read_only) || read_only.starts_with(writable))
    {
        anyhow::bail!(
            "approved Doctor path {} overlaps read-only source/config/reference path {}",
            writable.display(),
            read_only.display()
        );
    }
    Ok(())
}

fn revalidate_writable_paths(config: &Config, paths: &[PathBuf]) -> anyhow::Result<()> {
    let read_only_paths = protected_paths(config)?;
    let roots = config
        .doctor
        .allowed_write_roots
        .iter()
        .map(|root| root.canonicalize())
        .collect::<Result<Vec<_>, _>>()?;
    for path in paths {
        let canonical = path.canonicalize()?;
        if !roots.iter().any(|root| canonical.starts_with(root)) {
            anyhow::bail!(
                "approved Doctor path {} escaped allowed_write_roots",
                canonical.display()
            );
        }
        reject_read_only_overlap(&canonical, &read_only_paths)?;
    }
    Ok(())
}

fn canonical_target(path: &Path) -> anyhow::Result<PathBuf> {
    if path.exists() {
        return Ok(path.canonicalize()?);
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Doctor path {} has no parent", path.display()))?;
    let parent = parent.canonicalize()?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("Doctor path {} has no final component", path.display()))?;
    Ok(parent.join(name))
}

pub async fn start(
    config: &Config,
    attempt_id: i32,
    read_only: bool,
    scope: Option<&WriteScope>,
) -> anyhow::Result<DoctorRuntime> {
    let writable_paths = scope.map(|scope| scope.writable_paths.clone()).unwrap_or_default();
    revalidate_writable_paths(config, &writable_paths)?;
    let read_only_paths = protected_paths(config)?;
    let agent_home = config.execution.agent_home(&config.workspace_root);
    let source = config.doctor.source_dir.canonicalize().map_err(|error| {
        anyhow::anyhow!(
            "cannot canonicalize doctor.source_dir {}: {error}",
            config.doctor.source_dir.display()
        )
    })?;
    std::fs::create_dir_all(&agent_home)?;
    let agent_home = agent_home.canonicalize()?;
    if let Some(read_only) = read_only_paths
        .iter()
        .find(|path| agent_home.starts_with(path) || path.starts_with(&agent_home))
    {
        anyhow::bail!(
            "execution.agent_home {} overlaps doctor.source_dir or configured read-only path {}",
            agent_home.display(),
            read_only.display()
        );
    }
    if config.driver.kind == "kimi-acp" {
        crate::driver::kimi_config::provision(&config.driver.kimi_config, &agent_home, attempt_id)
            .map_err(anyhow::Error::msg)?;
    }
    match config.execution.mode {
        ExecutionMode::Host | ExecutionMode::Bwrap => {
            if config.execution.mode == ExecutionMode::Host && !read_only {
                anyhow::bail!("Doctor host write is forbidden; host analysis runs read-only through bwrap");
            }
            Ok(DoctorRuntime {
                exec: ExecEnv::Bwrap(BwrapExec {
                    launcher: std::env::current_exe().unwrap_or_else(|_| "remoter-agent".into()),
                    bwrap: config.execution.bwrap_binary.clone(),
                    slirp4netns: config.execution.slirp4netns_binary.clone(),
                    agent_home,
                    state_root: config.workspace_root.join("bwrap"),
                    devenv: false,
                    retained_commands: Vec::new(),
                    sessions_dir: config
                        .driver
                        .sessions_dir
                        .clone()
                        .unwrap_or_else(|| config.workspace_root.join("agent-home/.kimi-code/sessions")),
                    api_url: crate::bwrap::api_url(&config.api_url),
                    doctor: Some(DoctorBwrap {
                        writable_paths,
                        read_only_paths,
                    }),
                }),
                container: None,
            })
        }
        ExecutionMode::Container => {
            let image = config.doctor.container_image.as_deref().ok_or_else(|| {
                anyhow::anyhow!("doctor.container_image is required when execution.mode = \"container\"")
            })?;
            let container = container::start_doctor(container::DoctorContainerSpec {
                docker: &config.execution.docker_binary,
                attempt_id,
                image,
                source_dir: &source,
                agent_home: &agent_home,
                writable_paths: &writable_paths,
                read_only_paths: &read_only_paths,
            })
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            Ok(DoctorRuntime {
                exec: ExecEnv::Container(ContainerExec {
                    docker: config.execution.docker_binary.clone(),
                    container: container.name().to_string(),
                    work_dir: PathBuf::from(container::WORK_DIR),
                    devenv: false,
                    doctor: true,
                    sessions_dir: config
                        .driver
                        .sessions_dir
                        .clone()
                        .unwrap_or_else(|| config.workspace_root.join("agent-home/.kimi-code/sessions")),
                    api_url: container::container_api_url(&config.api_url),
                }),
                container: Some(container),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path, mode: &str, source: &Path) -> Config {
        let toml = format!(
            "api_url = \"http://localhost\"\nworkspace_root = \"{}\"\n\n[execution]\nmode = \"{}\"\n\n[doctor]\nwrite_enabled = true\nsource_dir = \"{}\"\nallowed_write_roots = [\"{}\"]\n\n[driver]\nkind = \"stub\"",
            dir.display(),
            mode,
            source.display(),
            dir.display(),
        );
        Config::from_toml_str(&toml, Some("token".to_string())).unwrap()
    }

    #[test]
    fn host_write_is_forbidden_before_sandbox_start() {
        let dir = std::env::temp_dir().join(format!("remoter-doctor-host-write-{}", std::process::id()));
        let source = dir.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let config = config(&dir, "host", &source);
        let action = DiagnosticAction {
            writable_paths: vec![dir.join("scratch").to_string_lossy().into_owned()],
            ..Default::default()
        };
        let error = WriteScope::validate(&config, &action).unwrap_err().to_string();
        assert!(error.contains("host write is forbidden"), "{error}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn write_scope_accepts_only_canonical_paths_below_approved_roots() {
        let dir = std::env::temp_dir().join(format!("remoter-doctor-write-scope-{}", std::process::id()));
        let source = dir.join("source");
        let scratch = dir.join("scratch");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        let config = config(&dir, "bwrap", &source);
        let action = DiagnosticAction {
            writable_paths: vec![scratch.to_string_lossy().into_owned()],
            ..Default::default()
        };
        let scope = WriteScope::validate(&config, &action).unwrap();
        assert_eq!(scope.writable_paths, vec![scratch.canonicalize().unwrap()]);
        let outside = DiagnosticAction {
            writable_paths: vec!["/tmp".to_string()],
            ..Default::default()
        };
        assert!(WriteScope::validate(&config, &outside).is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn source_can_never_become_writable_through_scope_or_parent_mount() {
        let dir = std::env::temp_dir().join(format!("remoter-doctor-source-ro-{}", std::process::id()));
        let source = dir.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let config = config(&dir, "bwrap", &source);
        for path in [source.clone(), dir.clone()] {
            let action = DiagnosticAction {
                writable_paths: vec![path.to_string_lossy().into_owned()],
                ..Default::default()
            };
            let error = WriteScope::validate(&config, &action).unwrap_err().to_string();
            assert!(error.contains("read-only source"), "{error}");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn config_reference_and_their_parent_mounts_can_never_become_writable() {
        let dir = std::env::temp_dir().join(format!("remoter-doctor-protected-ro-{}", std::process::id()));
        let source = dir.join("source");
        let protected = dir.join("protected");
        let kimi_config = protected.join("kimi-config.toml");
        let reference = protected.join("reference");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&reference).unwrap();
        std::fs::write(&kimi_config, "model = \"test\"").unwrap();
        let mut config = config(&dir, "bwrap", &source);
        config.driver.kimi_config = kimi_config.clone();
        config.doctor.read_only_paths = vec![reference.clone()];
        for path in [kimi_config, reference, protected] {
            let action = DiagnosticAction {
                writable_paths: vec![path.to_string_lossy().into_owned()],
                ..Default::default()
            };
            let error = WriteScope::validate(&config, &action).unwrap_err().to_string();
            assert!(error.contains("read-only source/config/reference"), "{error}");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn agent_home_cannot_alias_source_in_bwrap_or_container() {
        for mode in ["bwrap", "container"] {
            let dir = std::env::temp_dir().join(format!("remoter-doctor-home-overlap-{mode}-{}", std::process::id()));
            let source = dir.join("source");
            std::fs::create_dir_all(&source).unwrap();
            let toml = format!(
                "api_url = \"http://localhost\"\nworkspace_root = \"{}\"\n\n[execution]\nmode = \"{}\"\nagent_home = \"{}\"\n\n[doctor]\nsource_dir = \"{}\"\nallowed_write_roots = [\"{}\"]\ncontainer_image = \"doctor:test\"\n\n[driver]\nkind = \"stub\"",
                dir.display(),
                mode,
                source.display(),
                source.display(),
                dir.display()
            );
            let config = Config::from_toml_str(&toml, Some("token".to_string())).unwrap();
            let error = match start(&config, 1, true, None).await {
                Ok(_) => panic!("{mode}: overlapping agent_home was accepted"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("overlaps doctor.source_dir"), "{mode}: {error}");
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[tokio::test]
    async fn host_analysis_is_bwrap_read_only_but_host_write_is_rejected() {
        let dir = std::env::temp_dir().join(format!("remoter-doctor-host-read-only-{}", std::process::id()));
        let source = dir.join("source");
        std::fs::create_dir_all(&source).unwrap();
        let config = config(&dir, "host", &source);
        let runtime = start(&config, 1, true, None).await.unwrap();
        assert!(matches!(runtime.exec, ExecEnv::Bwrap(_)));
        runtime.teardown().await.unwrap();
        let error = match start(&config, 2, false, None).await {
            Ok(_) => panic!("host write was accepted"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("host write is forbidden"), "{error}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn approved_path_symlink_swap_is_rejected_before_mount() {
        for mode in ["bwrap", "container"] {
            let dir = std::env::temp_dir().join(format!("remoter-doctor-symlink-swap-{mode}-{}", std::process::id()));
            let source = dir.join("source");
            let scratch = dir.join("scratch");
            std::fs::create_dir_all(&source).unwrap();
            std::fs::create_dir_all(&scratch).unwrap();
            let config = config(&dir, mode, &source);
            let action = DiagnosticAction {
                writable_paths: vec![scratch.to_string_lossy().into_owned()],
                ..Default::default()
            };
            let scope = WriteScope::validate(&config, &action).unwrap();
            std::fs::remove_dir(&scratch).unwrap();
            std::os::unix::fs::symlink("/etc", &scratch).unwrap();
            let error = match start(&config, 1, false, Some(&scope)).await {
                Ok(_) => panic!("{mode}: swapped symlink was accepted"),
                Err(error) => error.to_string(),
            };
            assert!(error.contains("escaped allowed_write_roots"), "{mode}: {error}");
            std::fs::remove_dir_all(dir).ok();
        }
    }
}
