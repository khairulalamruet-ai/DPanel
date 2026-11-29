//! A tenant's own application (T12.07 Node.js, T12.08 Python): a container of the tenant.
//!
//! The container sits on the tenant's network only (no port is published) under the name
//! `bp-<account>-app-<name>`, where the account's web server reaches it. It runs the account's
//! files from one folder as the account's own user, with a read-only root, a memory limit and no
//! capabilities. The command is a list of words that is run as it is. The environment is
//! written to a file in a folder of the agent's state (mounted read-only) and read by a fixed
//! one-line start-up script, so that values with secrets never appear in the container's
//! description; the script is the only thing the container runs through `sh`.
//!
//! The dependencies are installed first (with `install`) in a one-off container: `npm ci` or
//! `npm install` when the folder has a `package.json`, `pip install -r requirements.txt` into
//! `.deps` when it has a `requirements.txt`.

use std::{os::unix::fs::PermissionsExt as _, sync::Arc, time::Duration};

use builtpanel_docker_manager::{ContainerSpec, DockerError, Network, Restart, Tmpfs, VolumeMount};
use builtpanel_domain::TenantUsername;
use builtpanel_node_protocol::{
    AgentError, ContainerRun, ErrorCode, Operation, Output, RunSettings, RuntimeEnv,
};
use builtpanel_tenant_stack::{Allowlist, Role, files_volume_name, network_name};

use super::{
    db,
    scan::state,
    sqlimport::failed,
    tenant::{TenantContext, docker_error, pull_with_fallback},
};

/// How long the install step may take.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Where the account's files are inside the container.
const APP_ROOT: &str = "/app";
/// Where the environment file is inside the container.
const ENV_DIR: &str = "/opt/bp-app";
/// What starts the application: read the environment, then become the command.
const START_SCRIPT: &str = ". /opt/bp-app/env.sh && exec \"$@\"";

fn invalid(what: &str) -> AgentError {
    AgentError::new(ErrorCode::InvalidArguments, what.to_owned())
}

fn role_of(kind: &str) -> Result<Role, AgentError> {
    match kind {
        "node" => Ok(Role::Node),
        "python" => Ok(Role::Python),
        "rust" => Ok(Role::Rust),
        "go" => Ok(Role::Go),
        "java" => Ok(Role::Java),
        "ruby" => Ok(Role::Ruby),
        "perl" => Ok(Role::Perl),
        "dotnet" => Ok(Role::Dotnet),
        "erlang" => Ok(Role::Erlang),
        _ => Err(invalid(
            "the application is node, python, rust, go, java, ruby, perl, dotnet or erlang",
        )),
    }
}

fn valid_name(name: &str) -> bool {
    (2..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The user (never root) and the data folder of a container: `/data` and the image's own user
/// unless the marketplace says otherwise.
fn run_settings(run: Option<&ContainerRun>) -> Result<RunSettings, AgentError> {
    run.map_or_else(
        || Ok((None, "/data".into())),
        |r| r.checked().map_err(invalid),
    )
}

/// A folder below the web directory: plain, relative, no `..`.
fn valid_dir(dir: &str) -> bool {
    dir.len() <= 200
        && !dir.starts_with('/')
        && !dir.split('/').any(|p| p == ".." || p == ".")
        && !dir.contains("//")
        && dir
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
}

/// Names a client may not set: they decide where and what the process loads, or are the
/// panel's own.
const RESERVED_ENV: [&str; 8] = [
    "PATH",
    "HOME",
    "PORT",
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "PYTHONPATH",
    "PYTHONHOME",
];

fn valid_env(env: &RuntimeEnv) -> Result<(), AgentError> {
    if env.0.len() > 50 {
        return Err(invalid("at most 50 environment variables"));
    }
    for (k, v) in &env.0 {
        let name_ok = !k.is_empty()
            && k.len() <= 64
            && k.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
            && k.bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
        if !name_ok || RESERVED_ENV.contains(&k.as_str()) {
            return Err(invalid(
                "an environment variable's name is not allowed (capitals, digits and _)",
            ));
        }
        if v.len() > 4096 || v.contains('\0') {
            return Err(invalid("an environment value is too long or has a NUL"));
        }
    }
    Ok(())
}

/// `export NAME='value'` lines, with every `'` in a value closed, escaped and reopened.
#[must_use]
pub fn env_script(env: &[(String, String)]) -> String {
    let mut out = String::new();
    for (k, v) in env {
        out.push_str("export ");
        out.push_str(k);
        out.push_str("='");
        out.push_str(&v.replace('\'', "'\\''"));
        out.push_str("'\n");
    }
    out
}

fn container_name(
    username: &TenantUsername,
    name: &str,
) -> Result<builtpanel_docker_manager::Name, AgentError> {
    db::name(&format!("bp-{}-app-{name}", username.as_str()))
}

fn install_script(kind: &str) -> &'static str {
    match kind {
        "node" => {
            "if [ -f package-lock.json ]; then npm ci --omit=dev --no-audit --no-fund; \
             elif [ -f package.json ]; then npm install --omit=dev --no-audit --no-fund; fi"
        }
        // The build: the program ends up in target/release/ (Cargo's own downloads in .cargo).
        "rust" => {
            "if [ -f Cargo.toml ]; then cargo build --release --locked 2>&1 || \
                   cargo build --release; fi"
        }
        // Every main package of the module, into bin/.
        "go" => "if [ -f go.mod ]; then mkdir -p bin && go build -trimpath -o bin/ ./...; fi",
        // Maven or the project's own Gradle wrapper; the jar ends up in target/ or build/libs/.
        "java" => {
            "if [ -f pom.xml ]; then mvn -B -q -DskipTests -Dmaven.repo.local=.m2/repository \
             package; elif [ -f gradlew ]; then sh ./gradlew --no-daemon -x test build; fi"
        }
        // The gems of the Gemfile, without the development and test groups, into vendor/bundle.
        "ruby" => "if [ -f Gemfile ]; then bundle install; fi",
        // The modules of the cpanfile (or Makefile.PL) into local/.
        "perl" => {
            "if [ -f cpanfile ] || [ -f Makefile.PL ]; then cpanm --notest --installdeps \
             -L local .; fi"
        }
        // The published program into out/ (start it with `dotnet out/<Name>.dll`).
        "dotnet" => {
            "set -- *.sln *.slnx *.csproj *.fsproj *.vbproj; for f; do [ -f \"$f\" ] && \
             exec dotnet publish \"$f\" -c Release -o out; done; true"
        }
        // A release in _build/prod/rel/.
        "erlang" => "if [ -f rebar.config ]; then rebar3 as prod release; fi",
        _ => {
            "if [ -f requirements.txt ]; then pip install --no-cache-dir \
             --disable-pip-version-check --target .deps -r requirements.txt; fi"
        }
    }
}

/// Where the tools of a runtime keep what they download and build: in the application's folder,
/// which the account owns (the image's own folders belong to root and its root is read-only).
fn kind_env(kind: &str, workdir: &str) -> Vec<(&'static str, String)> {
    const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
    match kind {
        "go" => vec![
            ("GOPATH", format!("{workdir}/.go")),
            ("GOCACHE", format!("{workdir}/.cache/go-build")),
            ("GOTOOLCHAIN", "local".into()),
            ("PATH", format!("{workdir}/bin:/usr/local/go/bin:{PATH}")),
        ],
        // (Maven's own downloads: -Dmaven.repo.local in the install step.)
        "java" => vec![("GRADLE_USER_HOME", format!("{workdir}/.gradle"))],
        "ruby" => vec![
            ("GEM_HOME", format!("{workdir}/vendor/bundle")),
            ("BUNDLE_PATH", format!("{workdir}/vendor/bundle")),
            ("BUNDLE_APP_CONFIG", format!("{workdir}/.bundle")),
            ("BUNDLE_WITHOUT", "development:test".into()),
            ("PATH", format!("{workdir}/vendor/bundle/bin:{PATH}")),
        ],
        "perl" => vec![
            ("PERL5LIB", format!("{workdir}/local/lib/perl5")),
            ("PERL_CPANM_HOME", "/tmp/.cpanm".into()),
            ("PATH", format!("{workdir}/local/bin:{PATH}")),
        ],
        "dotnet" => vec![
            ("DOTNET_CLI_HOME", "/tmp".into()),
            ("NUGET_PACKAGES", format!("{workdir}/.nuget/packages")),
            ("DOTNET_CLI_TELEMETRY_OPTOUT", "1".into()),
            ("DOTNET_NOLOGO", "1".into()),
        ],
        "erlang" => vec![("REBAR_CACHE_DIR", format!("{workdir}/.cache/rebar3"))],
        _ => Vec::new(),
    }
}

/// A container of an approved image (T12.12). The image's own start-up is used; the account's
/// files are not mounted. It is built the way every container here is: no capabilities, no new
/// privileges, a memory limit, a limit on processes, the account's own network and nothing
/// else (the container description has no way to ask for more). A volume of its own, `/data`, is
/// kept between restarts.
#[allow(clippy::too_many_arguments)]
async fn set_container(
    context: &Arc<TenantContext>,
    app_id: uuid::Uuid,
    username: &str,
    uid: u32,
    name: &str,
    image: Option<&str>,
    port: u16,
    memory_mb: u32,
    env: RuntimeEnv,
    run: Option<ContainerRun>,
) -> Result<Output, AgentError> {
    let username = TenantUsername::parse(username).map_err(|e| invalid(&e.to_string()))?;
    if uid < 10_000 || !valid_name(name) || port < 1024 || !(32..=4096).contains(&memory_mb) {
        return Err(invalid("the container's settings are not valid"));
    }
    valid_env(&env)?;
    let (user, data_path) = run_settings(run.as_ref())?;
    let image = builtpanel_docker_manager::ImageRef::parse(
        image.ok_or_else(|| invalid("a container needs an image"))?,
    )
    .map_err(|e| invalid(&e.to_string()))?;
    let docker = &context.docker;
    docker
        .pull_image(&image)
        .await
        .map_err(|e| docker_error(&e))?;
    let container = container_name(&username, name)?;
    let network = network_name(&username).map_err(|e| invalid(&e.to_string()))?;
    docker
        .ensure_network(&network, false)
        .await
        .map_err(|e| docker_error(&e))?;
    match docker.remove(&container, true).await {
        Ok(()) | Err(DockerError::NotFound) => {}
        Err(e) => return Err(docker_error(&e)),
    }
    let mut spec = ContainerSpec::new(container.clone(), image);
    spec.cpu_millis = 1000;
    spec.pids_limit = 256;
    spec.tenant = None;
    // An image that starts as root only to hand over to its own user is that user from the
    // start; it gets no capability either way.
    spec.user = user;
    // An image may write anywhere in its own file system (it is thrown away with the
    // container); what it keeps goes to /data.
    spec.writable_root = true;
    spec.role = Some("container".to_owned());
    spec.network = Network::Named(network);
    spec.memory_bytes = u64::from(memory_mb) * 1024 * 1024;
    spec.restart = Restart::UnlessStopped;
    spec.tmpfs = vec![Tmpfs {
        target: "/tmp".into(),
        size_bytes: 64 * 1024 * 1024,
    }];
    let data = db::name(&format!("bp-{}-app-{name}-data", username.as_str()))?;
    docker
        .create_volume(&data)
        .await
        .map_err(|e| docker_error(&e))?;
    // A new volume takes over what the image has at this path, with its owner.
    spec.volumes = vec![VolumeMount {
        volume: data,
        target: data_path,
        read_only: false,
    }];
    for (key, value) in env.0 {
        spec.env.insert(key, value);
    }
    spec.env.insert("PORT".into(), port.to_string());
    spec.labels
        .insert("app".into(), app_id.simple().to_string());
    docker
        .create_container(&spec)
        .await
        .map_err(|e| docker_error(&e))?;
    docker
        .start(&container)
        .await
        .map_err(|e| docker_error(&e))?;
    if let Err(why) = wait_up(docker, &container).await {
        let _ = docker.remove(&container, true).await;
        return Err(why);
    }
    Ok(Output::RuntimeAppSet {
        host: format!("{}:{port}", container.as_str()),
    })
}

/// `set_runtime_app`.
///
/// # Errors
/// [`AgentError`]: bad arguments (not retryable); Docker or the image failing (retryable); an
/// install that fails or an application that stops right after starting.
#[allow(clippy::too_many_lines)]
pub async fn set_runtime_app(
    context: Arc<TenantContext>,
    op: Operation,
) -> Result<Output, AgentError> {
    let Operation::SetRuntimeApp {
        app_id,
        tenant_id: _,
        username,
        uid,
        kind,
        version,
        name,
        dir,
        command,
        install,
        port,
        memory_mb,
        env,
        image,
        run,
    } = op
    else {
        return Err(super::wrong_operation());
    };
    if kind == "container" {
        return set_container(
            &context,
            app_id,
            &username,
            uid,
            &name,
            image.as_deref(),
            port,
            memory_mb,
            env.unwrap_or(RuntimeEnv(Vec::new())),
            run,
        )
        .await;
    }
    let role = role_of(&kind)?;
    let username = TenantUsername::parse(&username).map_err(|e| invalid(&e.to_string()))?;
    if uid < 10_000
        || !valid_name(&name)
        || !valid_dir(&dir)
        || port < 1024
        || !(32..=4096).contains(&memory_mb)
        || command.is_empty()
        || command.len() > 32
        || command
            .iter()
            .any(|w| w.is_empty() || w.len() > 500 || w.contains('\0'))
    {
        return Err(invalid("the application's settings are not valid"));
    }
    let env = env.unwrap_or(RuntimeEnv(Vec::new()));
    valid_env(&env)?;
    let allowlist = Allowlist::embedded().map_err(|e| failed(&format!("the image list: {e}")))?;
    let image = allowlist
        .runtime_image(role, &version)
        .map_err(|e| invalid(&e.to_string()))?
        .clone();
    let docker = &context.docker;
    let image = pull_with_fallback(docker, &allowlist, &image).await?;
    let container = container_name(&username, &name)?;
    let network = network_name(&username).map_err(|e| invalid(&e.to_string()))?;
    docker
        .ensure_network(&network, false)
        .await
        .map_err(|e| docker_error(&e))?;
    let files = files_volume_name(&username).map_err(|e| invalid(&e.to_string()))?;
    let workdir = if dir.is_empty() {
        APP_ROOT.to_owned()
    } else {
        format!("{APP_ROOT}/{dir}")
    };

    // The common shape of both containers: the tenant's own user, a read-only root, the
    // files in /app, scratch space in memory.
    let base = |container: builtpanel_docker_manager::Name, tmpfs_mb: u64| {
        let mut spec = ContainerSpec::new(container, image.clone());
        spec.user = Some((uid, uid));
        spec.cpu_millis = 1000;
        spec.pids_limit = 256;
        spec.tenant = None;
        spec.role = Some(kind.clone());
        spec.working_dir = Some(workdir.clone());
        spec.network = Network::Named(network.clone());
        spec.tmpfs = vec![Tmpfs {
            target: "/tmp".into(),
            size_bytes: tmpfs_mb * 1024 * 1024,
        }];
        spec.volumes = vec![VolumeMount {
            volume: files.clone(),
            target: APP_ROOT.into(),
            read_only: false,
        }];
        spec.env.insert("HOME".into(), "/tmp".into());
        spec.env
            .insert("npm_config_cache".into(), "/tmp/.npm".into());
        if kind == "rust" {
            // Cargo keeps what it downloads and builds next to the application, which the
            // account owns (the image's own Cargo folder belongs to root).
            spec.env
                .insert("CARGO_HOME".into(), format!("{workdir}/.cargo"));
            spec.env
                .insert("CARGO_TARGET_DIR".into(), format!("{workdir}/target"));
        }
        for (key, value) in kind_env(&kind, &workdir) {
            spec.env.insert(key.into(), value);
        }
        if kind == "python" {
            spec.env.insert("PYTHONUNBUFFERED".into(), "1".into());
            spec.env
                .insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
            spec.env
                .insert("PYTHONPATH".into(), format!("{workdir}/.deps"));
        }
        spec.labels
            .insert("app".into(), app_id.simple().to_string());
        spec
    };

    // The install step, in a container that exists only for it.
    if install {
        let job = db::name(&format!(
            "bp-{}-appinst-{}",
            username.as_str(),
            &app_id.simple().to_string()[..8]
        ))?;
        let _ = docker.remove(&job, true).await;
        let mut spec = base(job, 512);
        spec.memory_bytes = 1024 * 1024 * 1024;
        spec.entrypoint = vec!["sh".into(), "-c".into(), install_script(&kind).into()];
        let result = docker
            .run_to_end(&spec, INSTALL_TIMEOUT)
            .await
            .map_err(|e| docker_error(&e))?;
        if result.exit_code != 0 {
            let tail: String = result
                .output
                .chars()
                .rev()
                .take(600)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            return Err(failed(&format!(
                "installing the dependencies failed (exit code {}): {}",
                result.exit_code,
                tail.trim()
            )));
        }
    }

    // The environment, in a folder of the agent's state, mounted read-only.
    let dir_state = state(&context)?
        .join("apps")
        .join(format!("{}-{name}", username.as_str()));
    std::fs::create_dir_all(&dir_state)
        .map_err(|e| failed(&format!("cannot make the folder: {e}")))?;
    let script = dir_state.join("env.sh");
    std::fs::write(&script, env_script(&env.0))
        .map_err(|e| failed(&format!("cannot write the environment: {e}")))?;
    for (path, mode) in [(&dir_state, 0o755), (&script, 0o644)] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| failed(&format!("cannot set rights: {e}")))?;
    }
    // (The file is readable to the container's user; the folder is under the agent's state,
    // which only the agent and the container's user namespace reach.)
    let volume = db::name(&format!("bp-{}-app-{name}-env", username.as_str()))?;
    let _ = docker.remove_volume(&volume).await;
    docker
        .create_bind_volume(&volume, &dir_state, &state(&context)?)
        .await
        .map_err(|e| docker_error(&e))?;

    // The application. Replaced whole when it exists.
    match docker.remove(&container, true).await {
        Ok(()) | Err(DockerError::NotFound) => {}
        Err(e) => return Err(docker_error(&e)),
    }
    let mut spec = base(container.clone(), 64);
    spec.memory_bytes = u64::from(memory_mb) * 1024 * 1024;
    spec.restart = Restart::UnlessStopped;
    spec.env.insert("PORT".into(), port.to_string());
    match kind.as_str() {
        "node" => {
            spec.env.insert("NODE_ENV".into(), "production".into());
        }
        // ASP.NET Core listens where it is told (it would take 8080 otherwise).
        "dotnet" => {
            spec.env
                .insert("ASPNETCORE_HTTP_PORTS".into(), port.to_string());
        }
        "ruby" => {
            spec.env.insert("RACK_ENV".into(), "production".into());
            spec.env.insert("RAILS_ENV".into(), "production".into());
        }
        _ => {}
    }
    spec.volumes.push(VolumeMount {
        volume,
        target: ENV_DIR.into(),
        read_only: true,
    });
    spec.entrypoint = vec![
        "sh".into(),
        "-c".into(),
        START_SCRIPT.into(),
        "bp-app".into(),
    ];
    spec.command = command;
    docker
        .create_container(&spec)
        .await
        .map_err(|e| docker_error(&e))?;
    docker
        .start(&container)
        .await
        .map_err(|e| docker_error(&e))?;
    if let Err(why) = wait_up(docker, &container).await {
        // Not left to restart again and again.
        let _ = docker.remove(&container, true).await;
        return Err(why);
    }
    Ok(Output::RuntimeAppSet {
        host: format!("{}:{port}", container.as_str()),
    })
}

/// Waits until the application has been running steadily for a few seconds. One that stops (or
/// keeps restarting) is an error of the application, not of the node: it is not retried, and
/// the end of what it printed is part of the message.
async fn wait_up(
    docker: &builtpanel_docker_manager::DockerManager,
    container: &builtpanel_docker_manager::Name,
) -> Result<(), AgentError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    let mut up_since: Option<tokio::time::Instant> = None;
    let mut first_restarts: Option<i64> = None;
    loop {
        let info = docker
            .inspect(container)
            .await
            .map_err(|e| docker_error(&e))?;
        // Docker shows `restarting` between runs; Podman restarts at once, so a program that keeps
        // stopping looks `running` at every look. The restart count tells.
        let restarts = *first_restarts.get_or_insert(info.restart_count);
        let looping = info.restart_count > restarts;
        if info.running && info.status == "running" && !looping {
            let since = *up_since.get_or_insert_with(tokio::time::Instant::now);
            if since.elapsed() >= Duration::from_secs(4) {
                return Ok(());
            }
        } else {
            up_since = None;
            let stopped =
                looping || matches!(info.status.as_str(), "exited" | "dead" | "restarting");
            if stopped || tokio::time::Instant::now() >= deadline {
                let printed = docker
                    .logs(container, 0, 4000)
                    .await
                    .map(|read| {
                        read.lines
                            .iter()
                            .map(|l| l.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                let tail: String = {
                    let chars: Vec<char> = printed.trim().chars().collect();
                    chars[chars.len().saturating_sub(500)..].iter().collect()
                };
                return Err(failed(&format!(
                    "the application stopped right after starting (exit code {}): {tail}",
                    info.exit_code
                        .map_or_else(|| "?".to_owned(), |c| c.to_string())
                )));
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(failed("the application did not come up in time"));
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// `remove_runtime_app`.
///
/// # Errors
/// [`AgentError`]: bad arguments; Docker failing (retryable).
pub async fn remove_runtime_app(
    context: Arc<TenantContext>,
    op: Operation,
) -> Result<Output, AgentError> {
    let Operation::RemoveRuntimeApp {
        tenant_id: _,
        username,
        name,
    } = op
    else {
        return Err(super::wrong_operation());
    };
    let username = TenantUsername::parse(&username).map_err(|e| invalid(&e.to_string()))?;
    if !valid_name(&name) {
        return Err(invalid("the application's name is not valid"));
    }
    let docker = &context.docker;
    let container = container_name(&username, &name)?;
    let existed = match docker.remove(&container, true).await {
        Ok(()) => true,
        Err(DockerError::NotFound) => false,
        Err(e) => return Err(docker_error(&e)),
    };
    let _ = docker
        .remove_volume(&db::name(&format!(
            "bp-{}-app-{name}-env",
            username.as_str()
        ))?)
        .await;
    // A container's own data goes with it.
    let _ = docker
        .remove_volume(&db::name(&format!(
            "bp-{}-app-{name}-data",
            username.as_str()
        ))?)
        .await;
    let _ = std::fs::remove_dir_all(
        state(&context)?
            .join("apps")
            .join(format!("{}-{name}", username.as_str())),
    );
    Ok(Output::RuntimeAppRemoved { existed })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_container_runs_as_its_own_user_or_as_given_but_never_as_root() {
        assert_eq!(run_settings(None).unwrap(), (None, "/data".to_owned()));
        let run = |user: Option<&str>, data: Option<&str>| ContainerRun {
            user: user.map(str::to_owned),
            data_path: data.map(str::to_owned),
        };
        assert_eq!(
            run_settings(Some(&run(Some("999:999"), Some("/data/db")))).unwrap(),
            (Some((999, 999)), "/data/db".to_owned())
        );
        assert_eq!(
            run_settings(Some(&run(None, None))).unwrap(),
            (None, "/data".to_owned())
        );
        for bad in [
            run(Some("0:0"), None),
            run(Some("0:999"), None),
            run(Some("root"), None),
            run(None, Some("/proc/1")),
            run(None, Some("/a/../etc")),
            run(None, Some("relative")),
        ] {
            assert!(run_settings(Some(&bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn every_runtime_has_images_and_a_build_step_of_its_own() {
        let list = Allowlist::embedded().unwrap();
        let python = install_script("python");
        for kind in [
            "node", "python", "rust", "go", "java", "ruby", "perl", "dotnet", "erlang",
        ] {
            let role = role_of(kind).unwrap();
            assert!(!list.runtime_versions(role).is_empty(), "{kind}");
            assert!(kind == "python" || install_script(kind) != python, "{kind}");
        }
        assert!(role_of("container").is_err());
        // What the tools download stays in the application's folder.
        for (_, value) in kind_env("go", "/app/api") {
            assert!(value.contains("/app/api") || value == "local", "{value}");
        }
        assert!(kind_env("python", "/app").is_empty());
    }

    #[test]
    fn values_are_quoted_so_that_nothing_in_them_runs() {
        let script = env_script(&[
            ("A".into(), "plain".into()),
            ("B".into(), "it's $(whoami) `id`; rm -rf /".into()),
            ("C".into(), "line\nbreak".into()),
        ]);
        assert!(script.contains("export A='plain'\n"));
        assert!(script.contains("export B='it'\\''s $(whoami) `id`; rm -rf /'\n"));
        assert!(script.contains("export C='line\nbreak'\n"));
    }

    #[test]
    fn names_folders_and_environments_are_checked() {
        for ok in ["api", "my-app", "a1"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["a", "-a", "a-", "A", "a b", "a_b", ""] {
            assert!(!valid_name(bad), "{bad}");
        }
        for ok in ["", "api", "apps/api", "a.b/c_d-e"] {
            assert!(valid_dir(ok), "{ok}");
        }
        for bad in ["/etc", "../x", "a/../b", "a//b", "a b", "a;b", "./a"] {
            assert!(!valid_dir(bad), "{bad}");
        }
        assert!(valid_env(&RuntimeEnv(vec![("DATABASE_URL".into(), "x".into())])).is_ok());
        for bad in ["path", "PATH", "PORT", "LD_PRELOAD", "A B", "1A", ""] {
            assert!(
                valid_env(&RuntimeEnv(vec![(bad.into(), "x".into())])).is_err(),
                "{bad}"
            );
        }
    }
}
