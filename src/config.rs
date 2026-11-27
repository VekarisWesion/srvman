use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::specifier;

#[derive(Debug)]
pub struct Config {
    pub services: Vec<ServiceConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MainConfig {
    services_dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    #[serde(default, skip_deserializing)]
    pub name: String,
    pub command: Command,
    #[serde(default)]
    pub working_dir: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub autostart: bool,
    #[serde(default)]
    pub start_delay_ms: u64,
    #[serde(default)]
    pub restart: RestartPolicy,
    #[serde(default = "default_restart_delay")]
    pub restart_delay_ms: u64,
    #[serde(default = "default_stop_timeout")]
    pub stop_timeout_ms: u64,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Command {
    /// A shell line, run with `/bin/sh -c`.
    Shell(String),
    /// An argv vector, executed directly.
    Argv(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestartPolicy {
    Always,
    OnFailure,
    Never,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self::OnFailure
    }
}

impl RestartPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::OnFailure => "on-failure",
            Self::Never => "never",
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_restart_delay() -> u64 {
    1_000
}

fn default_stop_timeout() -> u64 {
    5_000
}

impl ServiceConfig {
    fn expand_specifiers(&mut self) {
        match &mut self.command {
            Command::Shell(line) => *line = specifier::expand(line),
            Command::Argv(args) => {
                for arg in args {
                    *arg = specifier::expand(arg);
                }
            }
        }
        if let Some(dir) = self.working_dir.take() {
            self.working_dir = Some(PathBuf::from(specifier::expand(&dir.to_string_lossy())));
        }
        for value in self.env.values_mut() {
            *value = specifier::expand(value);
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text =
            fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let main: MainConfig = serde_yaml::from_str(&text)
            .map_err(|e| format!("invalid YAML in {}: {e}", path.display()))?;

        let base = path.parent().unwrap_or_else(|| Path::new("."));
        let dir = if main.services_dir.is_absolute() {
            main.services_dir
        } else {
            base.join(main.services_dir)
        };

        let mut files = Vec::new();
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("cannot read services_dir {}: {e}", dir.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| format!("cannot read services_dir {}: {e}", dir.display()))?;
            let file = entry.path();
            if !file.is_file() {
                continue;
            }
            if matches!(
                file.extension().and_then(OsStr::to_str),
                Some("yaml") | Some("yml")
            ) {
                files.push(file);
            }
        }
        files.sort();
        if files.is_empty() {
            return Err(format!(
                "no .yaml or .yml service files in {}",
                dir.display()
            ));
        }

        let mut services = Vec::with_capacity(files.len());
        for file in files {
            let name = file
                .file_stem()
                .and_then(OsStr::to_str)
                .ok_or_else(|| format!("service file name is not UTF-8: {}", file.display()))?;
            let text = fs::read_to_string(&file)
                .map_err(|e| format!("cannot read {}: {e}", file.display()))?;
            let mut service: ServiceConfig = serde_yaml::from_str(&text)
                .map_err(|e| format!("invalid YAML in {}: {e}", file.display()))?;
            service.name = name.to_owned();
            service.expand_specifiers();
            services.push(service);
        }

        let config = Self { services };
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), String> {
        let mut names = HashSet::new();
        for service in &self.services {
            if service.name.is_empty()
                || service
                    .name
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || c == '/')
            {
                return Err(format!("invalid service name {:?}", service.name));
            }
            if !names.insert(service.name.as_str()) {
                return Err(format!("duplicate service '{}'", service.name));
            }
            match &service.command {
                Command::Shell(line) if line.trim().is_empty() => {
                    return Err(format!("service '{}' has an empty command", service.name));
                }
                Command::Argv(argv) if argv.is_empty() || argv[0].is_empty() => {
                    return Err(format!("service '{}' has an empty command", service.name));
                }
                _ => {}
            }
        }

        for service in &self.services {
            for dependency in &service.depends_on {
                if dependency == &service.name {
                    return Err(format!("service '{}' depends on itself", service.name));
                }
                if !names.contains(dependency.as_str()) {
                    return Err(format!(
                        "service '{}' depends on unknown service '{}'",
                        service.name, dependency
                    ));
                }
            }
        }

        self.boot_order()?;
        Ok(())
    }

    /// Start order, dependencies first. Ties keep YAML order.
    pub fn boot_order(&self) -> Result<Vec<usize>, String> {
        let mut position = HashMap::new();
        for (index, service) in self.services.iter().enumerate() {
            position.insert(service.name.as_str(), index);
        }

        let mut indegree = vec![0usize; self.services.len()];
        let mut dependents = vec![Vec::new(); self.services.len()];
        for (index, service) in self.services.iter().enumerate() {
            for dependency in &service.depends_on {
                let Some(&dependency_index) = position.get(dependency.as_str()) else {
                    return Err(format!(
                        "service '{}' depends on unknown service '{}'",
                        service.name, dependency
                    ));
                };
                indegree[index] += 1;
                dependents[dependency_index].push(index);
            }
        }

        let mut ready: BTreeSet<usize> = indegree
            .iter()
            .enumerate()
            .filter_map(|(index, count)| (*count == 0).then_some(index))
            .collect();
        let mut order = Vec::with_capacity(self.services.len());
        while let Some(&index) = ready.iter().next() {
            ready.remove(&index);
            order.push(index);
            for &dependent in &dependents[index] {
                indegree[dependent] -= 1;
                if indegree[dependent] == 0 {
                    ready.insert(dependent);
                }
            }
        }

        if order.len() != self.services.len() {
            return Err("service dependencies contain a cycle".to_string());
        }
        Ok(order)
    }
}
