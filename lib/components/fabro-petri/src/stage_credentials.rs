//! GitHub credentials for every process in a run's execution scopes.
//!
//! Git reads a private, renewable store outside the workspace. Processes get
//! the helper configuration and, when requested, a fresh `GITHUB_TOKEN` at
//! spawn. A long-lived agent's Git commands read the renewed store. A
//! one-shot container gets the token alone: the store lives in the scope's
//! sandbox, which the container does not share.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use fabro_github::token_source::{InstallationTokenSource, ResolvedToken};
use fabro_github::{GITHUB_CREDENTIAL_HELPER_KEY, GitHubCredentials, GitHubRepositoryAccess};
use fabro_static::EnvVars;
use fabro_types::settings::run::{RunIntegrationsGithubSettings, RunMode};
#[cfg(windows)]
use fabro_types::RunId;
use fabro_types::{GitHubRepositorySlug, RunSpec, RunTarget};
use fabro_util::shell;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use petri_runtime::executor::{
    AcquireContext, EnvError, EnvHandle, ExecEnv, Executor, Masker, ProcessSpec, ReleaseReport,
    ScopeOutcome, ScopeSpec, SpawnEnv, SpawnTarget,
};
use petri_runtime::ir::LogStream;
use smol_str::SmolStr;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time;
use tracing::warn;

const REFRESH_INTERVAL: Duration = Duration::from_mins(1);
const CREDENTIAL_TIMEOUT: Duration = Duration::from_secs(30);

/// Token policy resolved by Fabro, without GitHub policy in Petri.
#[derive(Clone)]
pub struct StageCredentials {
    git_tokens:   Arc<InstallationTokenSource>,
    api_tokens:   Option<Arc<InstallationTokenSource>>,
    repositories: Vec<GitHubRepositorySlug>,
}

impl StageCredentials {
    /// Default origin access is `read_tokens`, the read-only source the
    /// run's workspaces are fetched with. Declared permissions govern the
    /// integration token and additional repositories. Static tokens retain
    /// their existing scope; publication has a separate write-token source.
    pub fn for_run(
        spec: &RunSpec,
        credentials: Option<&GitHubCredentials>,
        read_tokens: Option<Arc<InstallationTokenSource>>,
    ) -> anyhow::Result<Option<Self>> {
        if spec.settings.run.execution.mode == RunMode::DryRun {
            return Ok(None);
        }
        let Some(RunTarget::Git(target)) = &spec.target else {
            return Ok(None);
        };
        let repository = target.clone().validate()?.repository().clone();
        let integration = spec
            .settings
            .run
            .integrations
            .github
            .resolve_integration()?;
        let Some(access) = GitHubRepositoryAccess::new(
            Some(&repository.https_url()),
            &integration.additional_repositories,
            integration.permissions.clone(),
        )?
        else {
            return Ok(None);
        };
        let Some(credentials) = credentials else {
            return Ok(None);
        };
        let api_tokens = integration
            .is_token_requested()
            .then(|| InstallationTokenSource::for_access(credentials, &access))
            .transpose()?;
        let contents_declared = integration
            .permissions
            .get("contents")
            .is_some_and(|value| {
                RunIntegrationsGithubSettings::contents_permission_allows_repository_access(value)
            });
        let (git_tokens, repositories) = match (&api_tokens, read_tokens) {
            (Some(tokens), _) if contents_declared => (
                Arc::clone(tokens),
                access.targets().into_iter().cloned().collect(),
            ),
            (_, Some(tokens)) => (tokens, vec![repository]),
            (_, None) => return Ok(None),
        };
        Ok(Some(Self {
            git_tokens,
            api_tokens,
            repositories,
        }))
    }

    pub(crate) fn executor(&self, inner: Arc<dyn Executor>, masker: Masker) -> Arc<dyn Executor> {
        Arc::new(CredentialExecutor {
            inner,
            credentials: self.clone(),
            masker,
            scopes: Mutex::new(HashMap::new()),
        })
    }
}

struct CredentialExecutor {
    inner:       Arc<dyn Executor>,
    credentials: StageCredentials,
    masker:      Masker,
    scopes:      Mutex<HashMap<String, ScopeRefresh>>,
}

struct ScopeRefresh {
    env:  Arc<CredentialEnv>,
    task: Option<JoinHandle<()>>,
}

impl Drop for ScopeRefresh {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[async_trait]
impl Executor for CredentialExecutor {
    async fn acquire(
        &self,
        scope: &ScopeSpec,
        ctx: &AcquireContext,
    ) -> Result<EnvHandle, EnvError> {
        let handle = self.inner.acquire(scope, ctx).await?;
        let env = match CredentialEnv::install(
            handle.exec(),
            self.credentials.clone(),
            self.masker.clone(),
        )
        .await
        {
            Ok(env) => Arc::new(env),
            Err(error) => {
                self.inner.release(handle, ScopeOutcome::Failed).await;
                return Err(error);
            }
        };
        // Only minted tokens renew; a static token's store never changes.
        let task = self
            .credentials
            .git_tokens
            .mints_installation_tokens()
            .then(|| {
                let env = Arc::clone(&env);
                tokio::spawn(async move {
                    loop {
                        time::sleep(REFRESH_INTERVAL).await;
                        if let Err(error) = env.refresh().await {
                            warn!(error = %env.masker.mask(&error.to_string()), "could not refresh the sandbox's GitHub credentials; retrying");
                        }
                    }
                })
            });
        self.scopes
            .lock()
            .await
            .insert(handle.instance().to_string(), ScopeRefresh {
                env: Arc::clone(&env),
                task,
            });
        Ok(handle.with_spawn_env(env))
    }

    async fn release(&self, handle: EnvHandle, outcome: ScopeOutcome) -> ReleaseReport {
        let mut problems = Vec::new();
        let refresh = self.scopes.lock().await.remove(handle.instance());
        if let Some(mut refresh) = refresh {
            if let Some(task) = refresh.task.take() {
                task.abort();
                let _ = task.await;
            }
            if refresh.env.cleanup().await.is_err() {
                problems.push("could not remove the sandbox's GitHub credential store".to_string());
            }
        }
        let mut report = self.inner.release(handle, outcome).await;
        report.problems.extend(problems);
        report
    }
}

struct CredentialEnv {
    inner:       Arc<dyn ExecEnv>,
    credentials: StageCredentials,
    masker:      Masker,
    store:       CredentialStore,
    /// The token generation the store holds; `None` before the first write.
    written:     Arc<Mutex<Option<u64>>>,
}

enum CredentialStore {
    Sandbox(String),
    #[cfg(windows)]
    Host(std::path::PathBuf),
}

impl CredentialStore {
    async fn create(inner: &Arc<dyn ExecEnv>) -> Result<Self, EnvError> {
        #[cfg(windows)]
        if inner.shares_host_filesystem() {
            let temp = std::env::temp_dir();
            let invalid_root = || {
                EnvError::backend(
                    "github",
                    "credential_store",
                    "could not resolve the host workspace or temporary directory",
                )
            };
            let temp_root = tokio::fs::canonicalize(&temp)
                .await
                .map_err(|_| invalid_root())?;
            let workspace = tokio::fs::canonicalize(inner.workspace_path())
                .await
                .map_err(|_| invalid_root())?;
            if temp_root.starts_with(workspace) {
                return Err(EnvError::backend(
                    "github",
                    "credential_store",
                    "the host temporary directory is inside the workspace",
                ));
            }
            let directory = temp.join(format!("fabro-git-credentials-{}", RunId::new()));
            if directory.to_str().is_none() {
                return Err(EnvError::backend(
                    "github",
                    "credential_store",
                    "the host credential directory is not valid UTF-8",
                ));
            }
            return tokio::task::spawn_blocking(move || {
                fabro_util::private_file::create_private_dir(&directory)
                    .map(|()| Self::Host(directory))
            })
            .await
            .map_err(|_| {
                EnvError::backend("github", "credential_store", "host directory task failed")
            })?
            .map_err(|_| {
                EnvError::backend(
                    "github",
                    "credential_store",
                    "could not create the private host credential directory",
                )
            });
        }
        let directory = command(
            inner,
            "umask 077; mktemp -d /tmp/fabro-git-credentials.XXXXXXXX",
            BTreeMap::new(),
        )
        .await?;
        Ok(Self::Sandbox(directory.trim().to_owned()))
    }

    fn path(&self) -> String {
        match self {
            Self::Sandbox(directory) => format!("{directory}/store"),
            // Git for Windows invokes helpers through its own shell. Forward
            // slashes keep the native path valid in that shell.
            #[cfg(windows)]
            Self::Host(directory) => directory.join("store").to_string_lossy().replace('\\', "/"),
        }
    }
}

impl CredentialEnv {
    /// Create the scope's private store directory and write the first store,
    /// removing the directory again when that write fails.
    async fn install(
        inner: Arc<dyn ExecEnv>,
        credentials: StageCredentials,
        masker: Masker,
    ) -> Result<Self, EnvError> {
        let store = CredentialStore::create(&inner).await?;
        let env = Self {
            inner,
            credentials,
            masker,
            store,
            written: Arc::new(Mutex::new(None)),
        };
        if let Err(error) = env.refresh().await {
            let _ = env.cleanup().await;
            return Err(error);
        }
        Ok(env)
    }

    fn store_path(&self) -> String {
        shell::shell_quote(&self.store.path())
    }

    async fn resolve(
        &self,
        tokens: &InstallationTokenSource,
        operation: &'static str,
    ) -> Result<ResolvedToken, EnvError> {
        let resolved = time::timeout(CREDENTIAL_TIMEOUT, tokens.resolve())
            .await
            .map_err(|_| EnvError::backend("github", operation, "token resolution timed out"))?
            .map_err(|_| EnvError::backend("github", operation, "token resolution failed"))?;
        self.masker.register_explicit(resolved.token.expose());
        Ok(resolved)
    }

    /// Rewrite the store when the token source has minted a new generation.
    async fn refresh(&self) -> Result<(), EnvError> {
        let mut written = Arc::clone(&self.written).lock_owned().await;
        let token = self
            .resolve(&self.credentials.git_tokens, "refresh")
            .await?;
        if *written == Some(token.snapshot.generation) {
            return Ok(());
        }
        let password = utf8_percent_encode(token.token.expose(), NON_ALPHANUMERIC).to_string();
        self.masker.register_explicit(&password);
        let store = self
            .credentials
            .repositories
            .iter()
            .flat_map(|repo| {
                [
                    format!("https://x-access-token:{password}@github.com/{repo}\n"),
                    format!("https://x-access-token:{password}@github.com/{repo}.git\n"),
                ]
            })
            .collect::<String>();
        let generation = token.snapshot.generation;
        #[cfg(windows)]
        if let CredentialStore::Host(directory) = &self.store {
            let path = directory.join("store");
            // Keep the write guard in the blocking task so cleanup also waits
            // for a write whose calling refresh task was cancelled.
            return tokio::task::spawn_blocking(move || {
                fabro_util::private_file::write_atomic(&path, store.as_bytes())?;
                *written = Some(generation);
                Ok::<_, std::io::Error>(())
            })
            .await
            .map_err(|_| {
                EnvError::backend("github", "credential_store", "host credential write task failed")
            })?
            .map_err(|_| {
                EnvError::backend(
                    "github",
                    "credential_store",
                    "could not write the private host credential file",
                )
            });
        }
        let path = self.store_path();
        command(
            &self.inner,
            &format!("umask 077; printf '%s' \"$FABRO_GIT_CREDENTIAL_STORE\" > {path}.new && mv -f {path}.new {path}"),
            BTreeMap::from([("FABRO_GIT_CREDENTIAL_STORE".into(), store.into())]),
        )
        .await?;
        *written = Some(generation);
        Ok(())
    }

    async fn cleanup(&self) -> Result<(), EnvError> {
        let _write = self.written.lock().await;
        match &self.store {
            CredentialStore::Sandbox(directory) => command(
                &self.inner,
                &format!("rm -rf -- {}", shell::shell_quote(directory)),
                BTreeMap::new(),
            )
            .await
            .map(|_| ()),
            #[cfg(windows)]
            CredentialStore::Host(directory) => match tokio::fs::remove_dir_all(directory).await {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(EnvError::backend(
                    "github",
                    "credential_store",
                    "could not remove the host credential directory",
                )),
            },
        }
    }

    fn git_env(&self, env: &mut BTreeMap<SmolStr, SmolStr>) -> Result<(), EnvError> {
        let count = env
            .get("GIT_CONFIG_COUNT")
            .map(ToString::to_string)
            .or_else(|| self.inner.ambient_env("GIT_CONFIG_COUNT"))
            .unwrap_or_else(|| "0".to_string())
            .parse::<usize>()
            .ok()
            .filter(|count| *count <= 256)
            .ok_or_else(|| {
                EnvError::backend("github", "environment", "invalid GIT_CONFIG_COUNT")
            })?;
        // Preserve fetch/publish headers and workflow configuration. The store
        // returns a credential only for an allowed repository path.
        let entries = [
            (
                "credential.https://github.com.useHttpPath",
                "true".to_string(),
            ),
            // The store entries use this identity. An ambient username
            // otherwise prevents Git from matching any managed entry.
            (
                "credential.https://github.com.username",
                "x-access-token".to_string(),
            ),
            (GITHUB_CREDENTIAL_HELPER_KEY, String::new()),
            (
                GITHUB_CREDENTIAL_HELPER_KEY,
                format!("store --file={}", self.store_path()),
            ),
            (
                "url.https://github.com/.insteadOf",
                "git@github.com:".to_string(),
            ),
            (
                "url.https://github.com/.insteadOf",
                "ssh://git@github.com/".to_string(),
            ),
        ];
        for index in 0..count {
            for prefix in ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_"] {
                let key = format!("{prefix}{index}");
                if !env.contains_key(key.as_str())
                    && let Some(value) = self.inner.ambient_env(&key)
                {
                    env.insert(key.into(), value.into());
                }
            }
        }
        for (offset, (key, value)) in entries.iter().enumerate() {
            env.insert(
                format!("GIT_CONFIG_KEY_{}", count + offset).into(),
                (*key).into(),
            );
            env.insert(
                format!("GIT_CONFIG_VALUE_{}", count + offset).into(),
                value.as_str().into(),
            );
        }
        env.insert(
            "GIT_CONFIG_COUNT".into(),
            (count + entries.len()).to_string().into(),
        );
        env.entry("GIT_TERMINAL_PROMPT".into())
            .or_insert_with(|| "0".into());
        Ok(())
    }
}

#[async_trait]
impl SpawnEnv for CredentialEnv {
    async fn apply(
        &self,
        target: SpawnTarget,
        env: &mut BTreeMap<SmolStr, SmolStr>,
    ) -> Result<(), EnvError> {
        // The managed token carries exactly the access the run declared, so
        // it replaces any `GITHUB_TOKEN` the process would otherwise see, as
        // Fabro's stage environment did before Petri.
        if let Some(tokens) = &self.credentials.api_tokens {
            let resolved = self.resolve(tokens, "resolve").await?;
            env.insert(EnvVars::GITHUB_TOKEN.into(), resolved.token.expose().into());
        }
        // The store and the helper configuration that names it live in the
        // scope's sandbox; a one-shot container cannot read either.
        if target == SpawnTarget::Process {
            self.refresh().await?;
            self.git_env(env)?;
        }
        Ok(())
    }
}

async fn command(
    env: &Arc<dyn ExecEnv>,
    script: &str,
    extra_env: BTreeMap<SmolStr, SmolStr>,
) -> Result<String, EnvError> {
    let spec = ProcessSpec::new("sh", &["-c", script])
        .with_timeout(Some(CREDENTIAL_TIMEOUT))
        .with_env(extra_env);
    run_process(env, spec).await
}

async fn run_process(env: &Arc<dyn ExecEnv>, spec: ProcessSpec) -> Result<String, EnvError> {
    let mut handle = env.spawn(spec).await?;
    let mut stdout = String::new();
    if let Some(mut lines) = handle.lines() {
        while let Some(line) = lines.recv().await {
            // Never echo stderr from an operation installing credentials.
            if line.stream == LogStream::Stdout {
                stdout.push_str(&line.line);
                stdout.push('\n');
            }
        }
    }
    if !handle.wait().await?.is_success() {
        return Err(EnvError::backend(
            "github",
            "credential_store",
            "credential store operation failed",
        ));
    }
    Ok(stdout)
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::Utc;
    use fabro_github::InstallationToken;
    use fabro_github::test_support::{self, InstallationTokenMinter};
    use fabro_types::test_support as types_support;
    use petri_runtime::executor::{MapSecrets, SecretProvider as _, StdinMode};
    use petri_runtime::ir::ScopeId;
    use tokio::io::AsyncWriteExt as _;

    use super::*;
    use crate::providers::{self, SandboxProviderConfig};

    /// The staged credential store holds a GitHub installation token, so no
    /// principal other than its owner may read it.
    ///
    /// Unix states that guarantee as a file mode. Windows has no file mode: the
    /// same guarantee is a property of the file's discretionary ACL. The
    /// mechanism differs by platform; the assertion does not - neither platform
    /// gets a weaker check, and the Windows arm is itself covered by tests that
    /// broaden the ACL and require the detector to fire (`src/acl_check.rs`).
    #[cfg(unix)]
    fn assert_credential_store_is_private(file: &str) {
        assert_eq!(
            fs::metadata(file).expect("file").permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(windows)]
    fn assert_credential_store_is_private(file: &str) {
        let directory = Path::new(file).parent().expect("credential directory");
        assert!(fabro_util::private_file::is_private_dir(directory).unwrap());
        assert!(fabro_util::private_file::is_private(Path::new(file)).unwrap());
        let violations = crate::acl_check::grants_beyond_owner(Path::new(file));
        assert!(
            violations.is_empty(),
            "the credential store grants access beyond its owner: {violations:?}"
        );
    }

    struct RotatingMinter(AtomicUsize);

    #[async_trait]
    impl InstallationTokenMinter for RotatingMinter {
        async fn mint(&self) -> anyhow::Result<InstallationToken> {
            let generation = self.0.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(InstallationToken {
                token:      format!("scripted-token-generation-{generation}"),
                // Each resolve exercises renewal without waiting an hour.
                expires_at: Utc::now() + chrono::Duration::minutes(5),
            })
        }
    }

    #[cfg(unix)]
    const MANAGED_TOKEN_CHECK: &str =
        "case $GITHUB_TOKEN in scripted-token-generation-*) exit 0;; *) exit 1;; esac";
    #[cfg(windows)]
    const MANAGED_TOKEN_CHECK: &str =
        "if ($env:GITHUB_TOKEN -like 'scripted-token-generation-*') { exit 0 }; exit 1";

    fn test_process(script: &str) -> ProcessSpec {
        #[cfg(unix)]
        let spec = ProcessSpec::new("sh", &["-c", script]);
        #[cfg(windows)]
        let spec = ProcessSpec::new(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", script],
        );
        spec.with_timeout(Some(CREDENTIAL_TIMEOUT))
    }

    fn credential_lookup(host: &str, repository: &str) -> String {
        #[cfg(unix)]
        return format!("printf 'protocol=https\\nhost={host}\\npath={repository}\\n\\n' | git credential fill");
        #[cfg(windows)]
        return format!("\"protocol=https`nhost={host}`npath={repository}`n`n\" | git credential fill");
    }

    fn git_config(entries: &[(&str, &str)]) -> BTreeMap<SmolStr, SmolStr> {
        let mut env = BTreeMap::from([("GIT_CONFIG_COUNT".into(), entries.len().to_string().into())]);
        for (index, (key, value)) in entries.iter().enumerate() {
            env.insert(format!("GIT_CONFIG_KEY_{index}").into(), (*key).into());
            env.insert(format!("GIT_CONFIG_VALUE_{index}").into(), (*value).into());
        }
        env
    }

    /// A scope acquired through the credential layer over a local sandbox.
    async fn acquire(
        name: &str,
        api: bool,
    ) -> (tempfile::TempDir, CredentialExecutor, EnvHandle, MapSecrets) {
        let dir = tempfile::tempdir().expect("directory");
        let runtime = providers::standard_runtime(&SandboxProviderConfig::default());
        let router = runtime.sandbox_router_for(dir.path()).expect("router");
        let secrets = MapSecrets::empty();
        let executor = CredentialExecutor {
            inner: router,
            credentials: credentials(api),
            masker: secrets.masker(),
            scopes: Mutex::new(HashMap::new()),
        };
        let handle = executor
            .acquire(
                &ScopeSpec::new(ScopeId::new(0), name),
                &AcquireContext::bare(),
            )
            .await
            .expect("acquire");
        (dir, executor, handle, secrets)
    }

    fn credentials(api: bool) -> StageCredentials {
        let tokens = test_support::installation_token_source(
            "acme/private",
            Arc::new(RotatingMinter(AtomicUsize::new(0))),
        );
        StageCredentials {
            git_tokens:   tokens.clone(),
            api_tokens:   api.then_some(tokens),
            repositories: vec![GitHubRepositorySlug::try_new("acme/private").expect("slug")],
        }
    }

    #[test]
    fn default_origin_access_does_not_request_an_api_token() {
        let mut spec = types_support::test_run_spec();
        spec.target = Some(
            serde_json::from_value(
                serde_json::json!({"kind":"git", "repo":"acme/private", "branch":"main"}),
            )
            .expect("target"),
        );
        let pat = GitHubCredentials::Pat("scripted-personal-access-token".to_string());
        let read = InstallationTokenSource::pat("scripted-personal-access-token".to_string());
        let default = StageCredentials::for_run(&spec, Some(&pat), Some(Arc::clone(&read)))
            .expect("policy")
            .expect("credentials");
        assert!(default.api_tokens.is_none());
        assert_eq!(default.repositories.len(), 1);
        spec.settings
            .run
            .integrations
            .github
            .permissions
            .insert("contents".to_string(), "read".into());
        spec.settings
            .run
            .integrations
            .github
            .additional_repositories
            .insert(GitHubRepositorySlug::try_new("acme/another").expect("slug"));
        let declared = StageCredentials::for_run(&spec, Some(&pat), Some(read))
            .expect("policy")
            .expect("credentials");
        assert!(declared.api_tokens.is_some());
        assert_eq!(declared.repositories.len(), 2);
    }

    #[tokio::test]
    async fn a_running_process_reads_renewed_git_credentials_and_release_cleans_up() {
        let (dir, executor, handle, secrets) = acquire("credentials", false).await;
        let env = handle.exec();
        let lookup = credential_lookup("github.com", "acme/private");
        #[cfg(unix)]
        let script = format!("{lookup}; printf 'READY\\n'; read answer; {lookup}");
        #[cfg(windows)]
        let script = format!("{lookup}; [Console]::WriteLine('READY'); [void][Console]::ReadLine(); {lookup}; exit $LASTEXITCODE");
        let mut process = env
            .spawn(
                test_process(&script)
                    .with_stdin(StdinMode::Piped)
                    .with_env(git_config(&[("credential.https://github.com.username", "ambient-user")])),
            )
            .await
            .expect("launch");
        let mut lines = process.lines().expect("lines");
        let mut first = String::new();
        while let Some(line) = lines.recv().await {
            if line.line == "READY" {
                break;
            }
            first.push_str(&line.line);
        }
        assert!(
            first.contains("password=scripted-token-generation-2"),
            "first token is delivered (password present: {}, masked: {}, stderr present: {})",
            first.contains("password="),
            first.contains("***"),
            first.contains("fatal:")
        );
        // Another spawn rotates the store while the original process lives.
        run_process(&env, test_process("exit 0"))
            .await
            .expect("refresh via spawn");
        process
            .stdin()
            .expect("stdin")
            .write_all(b"continue\n")
            .await
            .expect("continue");
        let mut second = String::new();
        while let Some(line) = lines.recv().await {
            second.push_str(&line.line);
        }
        assert!(
            second.contains("password=scripted-token-generation-3"),
            "the same process uses the renewed helper"
        );
        assert!(process.wait().await.expect("exit").is_success());
        assert!(
            !secrets
                .masker()
                .mask(&format!("{first}{second}"))
                .contains("scripted-token")
        );
        for (repository, expected) in [("acme/unrelated", false), ("acme/private.git", true)] {
            let lookup = credential_lookup("github.com", repository);
            #[cfg(windows)]
            let lookup = format!("{lookup}; exit $LASTEXITCODE");
            assert_eq!(run_process(&env, test_process(&lookup)).await.is_ok(), expected, "credential lookup for {repository}");
        }
        let unrelated_store = dir.path().join("another store");
        fs::write(
            &unrelated_store,
            "https://outside-user:synthetic-outside-token@example.invalid\n",
        )
        .expect("write synthetic non-GitHub credentials");
        let other_helper = format!(
            "store --file={}",
            shell::shell_quote(&unrelated_store.to_string_lossy().replace('\\', "/"))
        );
        let other_config = git_config(&[
            ("credential.https://example.invalid.helper", ""),
            ("credential.https://example.invalid.helper", &other_helper),
            ("credential.https://example.invalid.username", "outside-user"),
            ("credential.https://example.invalid.useHttpPath", "false"),
        ]);
        let other_lookup = credential_lookup("example.invalid", "acme/private");
        #[cfg(windows)]
        let other_lookup = format!("{other_lookup}; exit $LASTEXITCODE");
        let output = run_process(&env, test_process(&other_lookup).with_env(other_config))
            .await
            .expect("the unrelated host still uses its own helper");
        assert!(output.contains("username=outside-user"));
        assert!(output.contains("password=synthetic-outside-token"));
        let probe = run_process(
            &env,
            ProcessSpec::new("git", &["config", "--get", "credential.https://github.com.helper"])
                .with_timeout(Some(CREDENTIAL_TIMEOUT)),
        )
        .await
        .expect("helper");
        let file = executor.scopes.lock().await[handle.instance()].env.store.path();
        assert_eq!(probe.trim(), format!("store --file={}", shell::shell_quote(&file)));
        assert_credential_store_is_private(&file);
        let report = executor.release(handle, ScopeOutcome::Succeeded).await;
        assert!(report.is_clean(), "{report:?}");
        assert!(
            !Path::new(&file).exists(),
            "release removes the credential store"
        );
    }

    #[tokio::test]
    async fn a_container_gets_the_managed_token_but_no_store_configuration() {
        let dir = tempfile::tempdir().expect("directory");
        let runtime = providers::standard_runtime(&SandboxProviderConfig::default());
        let router = runtime.sandbox_router_for(dir.path()).expect("router");
        let handle = router
            .acquire(
                &ScopeSpec::new(ScopeId::new(0), "container-credentials"),
                &AcquireContext::bare(),
            )
            .await
            .expect("acquire");
        let store = dir.path().join("store-directory");
        #[cfg(windows)]
        let credential_store = CredentialStore::Host(store.clone());
        #[cfg(unix)]
        let credential_store = CredentialStore::Sandbox(store.display().to_string());
        let secrets = MapSecrets::empty();
        let env = CredentialEnv {
            inner:       handle.exec(),
            credentials: credentials(true),
            masker:      secrets.masker(),
            store:       credential_store,
            written:     Arc::new(Mutex::new(None)),
        };
        let mut container = BTreeMap::from([("GITHUB_TOKEN".into(), "explicit".into())]);
        env.apply(SpawnTarget::Container, &mut container)
            .await
            .expect("apply");
        assert!(
            container["GITHUB_TOKEN"].starts_with("scripted-token-generation-"),
            "the managed token replaces an explicit one in a container too"
        );
        assert!(
            !container.keys().any(|key| key.starts_with("GIT_CONFIG")),
            "no helper configuration names the scope's store"
        );
        assert!(!store.exists(), "a container spawn writes no store");
        let mut process = BTreeMap::new();
        fs::create_dir(&store).expect("store directory");
        env.apply(SpawnTarget::Process, &mut process)
            .await
            .expect("apply");
        assert!(process.contains_key("GIT_CONFIG_COUNT"));
        assert!(
            store.join("store").exists(),
            "a process spawn refreshes the store"
        );
        assert!(
            router
                .release(handle, ScopeOutcome::Succeeded)
                .await
                .is_clean()
        );
    }

    #[tokio::test]
    async fn declared_api_tokens_reach_processes_and_replace_explicit_values() {
        let (_dir, executor, handle, secrets) = acquire("api-credentials", true).await;
        let env = handle.exec();
        run_process(&env, test_process(MANAGED_TOKEN_CHECK))
            .await
            .expect("the integration token reaches the child");
        run_process(
            &env,
            test_process(MANAGED_TOKEN_CHECK)
                .with_env(BTreeMap::from([("GITHUB_TOKEN".into(), "command-token-override".into())])),
        )
        .await
        .expect("the managed token replaces an explicit one");
        assert!(
            secrets
                .masker()
                .contains_secret("scripted-token-generation-3")
        );
        assert!(
            executor
                .release(handle, ScopeOutcome::Succeeded)
                .await
                .is_clean()
        );
    }

    #[cfg(windows)]
    struct GatedMinter {
        inner: RotatingMinter,
        started: tokio::sync::Notify,
        proceed: tokio::sync::Notify,
    }

    #[cfg(windows)]
    #[async_trait]
    impl InstallationTokenMinter for GatedMinter {
        async fn mint(&self) -> anyhow::Result<InstallationToken> {
            let token = self.inner.mint().await?;
            if self.inner.0.load(Ordering::SeqCst) == 2 {
                self.started.notify_one();
                self.proceed.notified().await;
            }
            Ok(token)
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_git_reads_a_private_store_with_spaces_and_failed_refresh_cleans_up() {
        use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};

        let root = tempfile::tempdir().expect("fixture root");
        let runtime = providers::standard_runtime(&SandboxProviderConfig::default());
        let router = runtime.sandbox_router_for(root.path()).expect("router");
        let scope = router
            .acquire(&ScopeSpec::new(ScopeId::new(0), "quoted-store"), &AcquireContext::bare())
            .await
            .expect("acquire");
        let directory = root.path().join("credential store with spaces");
        fabro_util::private_file::create_private_dir(&directory).expect("credential directory");
        let path = directory.join("store");
        let workspace = Path::new(scope.exec().workspace_path()).canonicalize().expect("workspace root");
        assert!(!directory.canonicalize().expect("credential root").starts_with(workspace));
        let minter = Arc::new(GatedMinter {
            inner: RotatingMinter(AtomicUsize::new(0)),
            started: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        });
        let mut credentials = credentials(false);
        credentials.git_tokens = test_support::installation_token_source("acme/private", minter.clone());
        let env = Arc::new(CredentialEnv {
            inner: scope.exec(),
            credentials,
            masker: MapSecrets::empty().masker(),
            store: CredentialStore::Host(directory.clone()),
            written: Arc::new(Mutex::new(None)),
        });
        let wrapped = scope.with_spawn_env(env.clone());
        let script = format!("{}; exit $LASTEXITCODE", credential_lookup("github.com", "acme/private"));
        let spec = test_process(&script)
            .with_env(git_config(&[("credential.https://github.com.username", "ambient-user")]));
        let output = run_process(&wrapped.exec(), spec)
            .await
            .expect("Git reads the configured private helper");
        assert!(output.contains("password=scripted-token-generation-1"));
        assert_credential_store_is_private(path.to_str().expect("fixture path"));

        // An exclusive reader denies FILE_SHARE_DELETE. The next replacement
        // therefore fails without removing the last private generation.
        let mut reader = tokio::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .await
            .expect("hold the private credential file open");
        let mut original = Vec::new();
        reader.read_to_end(&mut original).await.expect("read the first generation");
        let refreshing = Arc::clone(&env);
        let refresh = tokio::spawn(async move { refreshing.refresh().await });
        let deadline = Duration::from_secs(5);
        time::timeout(deadline, minter.started.notified()).await.expect("renewal started");
        // Poll the real cleanup while renewal is in flight. Keep the pending
        // future local so it cannot delete the path until the reader closes.
        let mut cleanup = std::pin::pin!(env.cleanup());
        assert!(time::timeout(Duration::from_millis(100), &mut cleanup).await.is_err());
        assert!(directory.exists(), "cleanup waits for the in-flight refresh");
        minter.proceed.notify_one();
        let result = time::timeout(deadline, refresh).await.expect("refresh finishes").expect("refresh task");
        assert!(result.is_err(), "refresh must report failed replacement");
        reader.seek(std::io::SeekFrom::Start(0)).await.expect("rewind retained reader");
        let mut retained = Vec::new();
        reader.read_to_end(&mut retained).await.expect("read the retained generation");
        assert!(original == retained, "a failed replacement must preserve the original credential bytes");
        drop(reader);
        let published = tokio::fs::read(&path).await.expect("reopen the published store");
        assert!(
            !original.is_empty() && original == published,
            "the published path must still resolve to the original nonempty credential bytes"
        );
        time::timeout(deadline, cleanup).await.expect("cleanup finishes")
            .expect("remove the store after failed refresh");
        assert_eq!(*env.written.lock().await, Some(1), "failed refresh must not publish its generation");
        assert!(!directory.exists());
        assert!(router.release(wrapped, ScopeOutcome::Failed).await.is_clean());
    }
}
