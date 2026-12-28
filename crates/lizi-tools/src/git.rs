use anyhow::{bail, ensure, Context, Result};
use lizi_sandbox::{has_multiple_links, SandboxPolicy, PRIVATE_GIT_PATHSPEC};
use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

const DIFF_OPTIONS: &[&str] = &[
    "--no-renames",
    "--no-ext-diff",
    "--no-textconv",
    "--ignore-submodules=all",
    "--no-color",
    "--submodule=short",
];

/// Inspect only the selected portion of a local Git repository, with fixed read-only commands.
pub async fn project_git_review(policy: &SandboxPolicy, staged: bool) -> Result<(String, String)> {
    let git = ReviewGit::open(policy).await?;
    let private = git.private_pathspecs(policy).await?;
    let status = git
        .run(
            &[
                "status",
                "--porcelain=v1",
                "--no-renames",
                "--ignore-submodules=all",
                "--untracked-files=normal",
            ],
            &private,
        )
        .await?;
    let mut diff = vec!["diff"];
    diff.extend_from_slice(DIFF_OPTIONS);
    if staged {
        diff.push("--cached");
    }
    let diff = git.run(&diff, &private).await?;
    Ok((
        String::from_utf8_lossy(&status).into_owned(),
        String::from_utf8_lossy(&diff).into_owned(),
    ))
}

pub async fn git_private_pathspecs(policy: &SandboxPolicy) -> Result<Vec<OsString>> {
    ReviewGit::open(policy)
        .await?
        .private_pathspecs(policy)
        .await
}

struct ReviewGit {
    executable: PathBuf,
    workspace: PathBuf,
    repository: PathBuf,
    git_dir: PathBuf,
    config: Vec<u8>,
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 || metadata.file_type().is_symlink()
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn resolve_git_executable(workspace: &Path, repository: &Path) -> Result<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(windows)]
    {
        for var in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(base) = std::env::var_os(var) {
                candidates.push(PathBuf::from(base).join("Git/cmd/git.exe"));
            }
        }
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            candidates.push(PathBuf::from(base).join("Programs/Git/cmd/git.exe"));
        }
    }
    #[cfg(not(windows))]
    candidates.extend(
        [
            "/usr/bin/git",
            "/usr/local/bin/git",
            "/opt/homebrew/bin/git",
        ]
        .map(PathBuf::from),
    );
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            if directory.is_absolute() {
                candidates.push(directory.join(if cfg!(windows) { "git.exe" } else { "git" }));
            }
        }
    }
    for candidate in candidates {
        if !candidate.is_absolute() {
            continue;
        }
        let Ok(physical) = candidate.canonicalize() else {
            continue;
        };
        if physical.is_file()
            && !physical.starts_with(workspace)
            && !physical.starts_with(repository)
        {
            return git_cli_path(&physical);
        }
    }
    bail!("Git is not installed in a trusted executable search location")
}

fn null_file() -> &'static str {
    if cfg!(windows) {
        "NUL"
    } else {
        "/dev/null"
    }
}

/// Git for Windows accepts conventional absolute paths, but its repository and
/// config option parsing does not consistently support Win32 verbatim paths.
fn git_cli_path(path: &Path) -> Result<PathBuf> {
    #[cfg(windows)]
    {
        let path = path.to_str().context("Git path is not valid Unicode")?;
        if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{rest}")));
        }
        if let Some(rest) = path.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(rest));
        }
        Ok(PathBuf::from(path))
    }
    #[cfg(not(windows))]
    Ok(path.to_owned())
}

fn literal_exclusion(path: &Path) -> Result<OsString> {
    let mut spec = OsString::from(":(top,exclude,literal)");
    #[cfg(windows)]
    spec.push(
        path.to_str()
            .context("Git path is not valid Unicode")?
            .replace('\\', "/"),
    );
    #[cfg(not(windows))]
    spec.push(path);
    Ok(spec)
}

fn fixed_git_command(executable: &Path) -> Command {
    let mut git = Command::new(executable);
    // No inherited Git variables, user config, credentials, proxies or PATH.
    git.env_clear();
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        git.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        for name in ["SystemRoot", "WINDIR", "SYSTEMDRIVE"] {
            if let Some(value) = std::env::var_os(name) {
                git.env(name, value);
            }
        }
    }
    git.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_file())
        .env("GIT_CONFIG_SYSTEM", null_file())
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .current_dir(executable.parent().unwrap_or(Path::new("/")))
        .kill_on_drop(true);
    git
}

async fn output(mut git: Command, operation: &str) -> Result<Vec<u8>> {
    const LIMIT: usize = 16 * 1024 * 1024;
    // Untrusted configuration errors may include credential-bearing values.
    // Discard stderr and bound stdout while it is read, before allocating an
    // arbitrarily large diff. kill_on_drop covers timeout and output overflow.
    let mut child = git
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("could not start trusted Git executable")?;
    tokio::time::timeout(Duration::from_secs(15), async {
        let stdout = child.stdout.take().context("missing Git stdout")?;
        let mut bytes = Vec::new();
        stdout
            .take((LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            bytes.len() <= LIMIT,
            "Git {operation} output exceeds the review size limit"
        );
        let status = child.wait().await?;
        ensure!(
            status.success(),
            "Git {operation} failed (exit {:?})",
            status.code()
        );
        Ok(bytes)
    })
    .await
    .context("Git workspace inspection timed out")?
}

fn private_name(name: &OsStr) -> bool {
    let name = name
        .to_string_lossy()
        .trim_end_matches(['.', ' '])
        .to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".git"
            | ".lizi"
            | ".ssh"
            | ".aws"
            | ".gnupg"
            | ".docker"
            | ".netrc"
            | ".npmrc"
            | ".pypirc"
            | ".git-credentials"
            | ".env"
            | ".envrc"
            | ".htpasswd"
            | "credentials.json"
            | "secrets.json"
            | "token.json"
            | "id_rsa"
            | "id_ed25519"
    ) || name.starts_with(".env.")
        || name.starts_with("secrets.")
        || name.ends_with(".pem")
        || name.ends_with(".p12")
        || name.ends_with(".pfx")
        || name.ends_with(".key")
}

fn is_private_path(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(name) => private_name(name),
        _ => true,
    })
}

fn linked_or_hidden(path: &Path, metadata: &fs::Metadata) -> Result<bool> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 2 != 0 {
            return Ok(true);
        }
    }
    Ok(is_link(metadata) || (metadata.is_file() && has_multiple_links(path)?))
}

fn inspect_git_metadata(git_dir: &Path) -> Result<()> {
    for path in [
        "commondir",
        "config.worktree",
        "objects/info/alternates",
        "objects/info/http-alternates",
    ] {
        ensure!(
            fs::symlink_metadata(git_dir.join(path))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
            "Git review declined external or linked metadata"
        );
    }
    let mut dirs = vec![git_dir.to_owned()];
    while let Some(directory) = dirs.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            ensure!(
                !is_link(&metadata),
                "Git review declined linked repository metadata"
            );
            if metadata.is_dir() {
                if path != git_dir.join("hooks") {
                    dirs.push(path);
                }
            } else {
                ensure!(
                    metadata.is_file() && !has_multiple_links(&path)?,
                    "Git review declined aliased repository metadata"
                );
                ensure!(
                    path.extension() != Some(OsStr::new("promisor")),
                    "Git review declined a partial clone"
                );
            }
        }
    }
    Ok(())
}

fn allowed_config(key: &str) -> bool {
    // Explicitly allow ordinary checkout settings and inert branch/remote metadata.
    // Includes, arbitrary filters/diff/credential commands and partial clones fail closed.
    matches!(
        key,
        "core.repositoryformatversion"
            | "core.filemode"
            | "core.bare"
            | "core.logallrefupdates"
            | "core.ignorecase"
            | "core.symlinks"
            | "core.autocrlf"
            | "core.eol"
            | "core.safecrlf"
            | "core.precomposeunicode"
            | "core.checkstat"
            | "core.trustctime"
            | "core.ignorestat"
            | "core.untrackedcache"
            | "core.fscache"
            | "core.fsmonitor"
            | "core.hookspath"
            | "core.longpaths"
            | "core.quotepath"
            | "core.abbrev"
            | "core.attributesfile"
            | "core.excludesfile"
            | "core.sparsecheckout"
            | "core.sparsecheckoutcone"
            | "core.splitindex"
            | "user.name"
            | "user.email"
            | "user.signingkey"
            | "extensions.objectformat"
            | "extensions.refstorage"
            | "init.defaultbranch"
            | "push.default"
            | "pull.ff"
            | "pull.rebase"
            | "commit.gpgsign"
            | "tag.gpgsign"
            | "status.showuntrackedfiles"
    ) || (key.starts_with("remote.")
        && [".url", ".pushurl", ".fetch", ".tagopt"]
            .iter()
            .any(|suffix| key.ends_with(suffix)))
        || (key.starts_with("branch.")
            && [
                ".remote",
                ".merge",
                ".rebase",
                ".pushremote",
                ".description",
            ]
            .iter()
            .any(|suffix| key.ends_with(suffix)))
}

impl ReviewGit {
    async fn open(policy: &SandboxPolicy) -> Result<Self> {
        let workspace = policy.workspace_root.canonicalize()?;
        let mut repository = None;
        for ancestor in workspace.ancestors() {
            match fs::symlink_metadata(ancestor.join(".git")) {
                Ok(metadata) => {
                    ensure!(
                        metadata.is_dir() && !is_link(&metadata),
                        "Git review requires a self-contained repository"
                    );
                    repository = Some(ancestor.to_owned());
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let repository = repository.context("not a Git working tree")?;
        let git_dir = repository.join(".git");
        inspect_git_metadata(&git_dir)?;
        let executable = resolve_git_executable(&workspace, &repository)?;
        let config_path = git_dir.join("config");
        let config = fs::read(&config_path).context("could not inspect local Git configuration")?;
        ensure!(
            config.len() <= 1024 * 1024,
            "Git configuration exceeds the review size limit"
        );
        let mut command = fixed_git_command(&executable);
        command
            .args(["config", "--no-includes", "--file"])
            .arg(git_cli_path(&config_path)?)
            .args(["--null", "--list"]);
        let entries = output(command, "configuration inspection").await?;
        for entry in entries.split(|b| *b == 0).filter(|entry| !entry.is_empty()) {
            let key = entry.split(|b| *b == b'\n').next().unwrap_or_default();
            let key = std::str::from_utf8(key)
                .context("invalid Git configuration key")?
                .to_ascii_lowercase();
            ensure!(
                allowed_config(&key),
                "Git review declined a non-standard local configuration setting"
            );
        }
        let review = Self {
            executable,
            workspace,
            repository,
            git_dir,
            config,
        };
        review.confirm_config()?;
        Ok(review)
    }

    fn confirm_config(&self) -> Result<()> {
        let config = self.git_dir.join("config");
        let metadata = fs::symlink_metadata(&config)?;
        ensure!(
            metadata.is_file() && !is_link(&metadata) && !has_multiple_links(&config)?,
            "Git configuration has changed location"
        );
        ensure!(
            fs::read(config)? == self.config,
            "Git configuration changed during inspection; retry the review"
        );
        Ok(())
    }

    async fn run(&self, args: &[&str], private: &[OsString]) -> Result<Vec<u8>> {
        self.confirm_config()?;
        ensure!(
            private
                .iter()
                .map(|path| path.to_string_lossy().len() + 3)
                .sum::<usize>()
                < 24_000,
            "too many private Git paths to inspect safely"
        );
        let mut git = fixed_git_command(&self.executable);
        git.arg("-C")
            .arg(git_cli_path(&self.workspace)?)
            .arg("--git-dir")
            .arg(git_cli_path(&self.git_dir)?)
            .arg("--work-tree")
            .arg(git_cli_path(&self.repository)?)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.fscache=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "credential.helper=",
                "-c",
                "protocol.allow=never",
                "-c",
                "core.quotePath=false",
                "--no-pager",
                "--no-optional-locks",
            ])
            .arg("-c")
            .arg(format!("core.hooksPath={}", null_file()))
            .arg("-c")
            .arg(format!("core.attributesFile={}", null_file()))
            .arg("-c")
            .arg(format!("core.excludesFile={}", null_file()))
            .args(args)
            .args(["--", ".", PRIVATE_GIT_PATHSPEC])
            .args(private);
        let result = output(git, args[0]).await?;
        self.confirm_config()?;
        Ok(result)
    }

    async fn private_pathspecs(&self, policy: &SandboxPolicy) -> Result<Vec<OsString>> {
        let prefix = self.workspace.strip_prefix(&self.repository)?;
        let paths = policy.workspace_search_policy()?;
        let mut excluded = BTreeSet::new();
        // Before Git compares contents, exclude every linked, hidden or private
        // path in the worktree, including untracked aliases.
        let mut dirs = vec![PathBuf::new()];
        while let Some(directory) = dirs.pop() {
            for entry in fs::read_dir(self.workspace.join(&directory))? {
                let entry = entry?;
                let relative = directory.join(entry.file_name());
                let metadata = fs::symlink_metadata(entry.path())?;
                if is_private_path(&relative)
                    || linked_or_hidden(&entry.path(), &metadata)?
                    || paths.resolve_path(&relative).is_err()
                {
                    ensure!(
                        !matches!(
                            entry.file_name().to_str(),
                            Some(".gitignore" | ".gitattributes")
                        ),
                        "Git review declined a linked or hidden ignore/attribute file"
                    );
                    excluded.insert(literal_exclusion(&prefix.join(relative))?);
                } else if metadata.is_dir() {
                    dirs.push(relative);
                }
            }
        }
        // Git reads ignore and attribute files in the ancestor directories of a
        // selected subdirectory. No linked control files may be consulted.
        for ancestor in self
            .workspace
            .ancestors()
            .skip(1)
            .take_while(|path| path.starts_with(&self.repository))
        {
            for filename in [".gitignore", ".gitattributes"] {
                let path = ancestor.join(filename);
                if let Ok(metadata) = fs::symlink_metadata(&path) {
                    ensure!(
                        metadata.is_file() && !is_link(&metadata) && !has_multiple_links(&path)?,
                        "Git review declined an aliased ancestor ignore/attribute file"
                    );
                }
            }
        }
        let initial: Vec<_> = excluded.iter().cloned().collect();
        let (tracked, staged) = tokio::try_join!(
            self.run(&["ls-files", "--cached", "-z", "--full-name"], &initial),
            self.run(
                &[
                    "diff",
                    "--cached",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--ignore-submodules=all"
                ],
                &initial
            ),
        )?;
        for name in tracked
            .split(|byte| *byte == 0)
            .chain(staged.split(|byte| *byte == 0))
            .filter(|name| !name.is_empty())
        {
            let repo_path = git_path(name)?;
            let relative = Path::new(&repo_path)
                .strip_prefix(prefix)
                .context("Git path is outside selected workspace")?;
            if is_private_path(relative) || paths.resolve_path(relative).is_err() {
                excluded.insert(literal_exclusion(Path::new(&repo_path))?);
            }
        }
        ensure!(
            excluded
                .iter()
                .map(|path| path.to_string_lossy().len() + 3)
                .sum::<usize>()
                < 24_000,
            "too many private Git paths to inspect safely"
        );
        Ok(excluded.into_iter().collect())
    }
}

fn git_path(bytes: &[u8]) -> Result<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(OsString::from_vec(bytes.to_vec()))
    }
    #[cfg(not(unix))]
    Ok(std::str::from_utf8(bytes)
        .context("invalid UTF-8 Git path")?
        .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    async fn fixture_git(executable: &Path, repo: &Path, args: &[&str]) {
        let mut command = fixed_git_command(executable);
        command
            .arg("-C")
            .arg(git_cli_path(repo).unwrap())
            .args(args);
        output(command, "synthetic fixture preparation")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn project_git_review_checks_staged_and_working_changes_and_rejects_unsafe_config() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let root = Fixture(temp.join(lizi_protocol::new_id("lizi_git_review")));
        fs::create_dir(&root.0).unwrap();
        let Ok(executable) = resolve_git_executable(&root.0, &root.0) else {
            return;
        };
        fixture_git(&executable, &root.0, &["init", "-q"]).await;
        let workspace = root.0.join("subfolder");
        fs::create_dir_all(workspace.join(".lizi")).unwrap();
        fs::write(workspace.join("normal.txt"), "visible-staged\n").unwrap();
        fs::write(workspace.join(".env"), "synthetic-environment-credential\n").unwrap();
        fs::write(workspace.join(".lizi/config.json"), "synthetic-secret\n").unwrap();
        fs::hard_link(
            workspace.join(".lizi/config.json"),
            workspace.join("alias's file.json"),
        )
        .unwrap();
        fs::write(root.0.join("outside.txt"), "outside-selected-project\n").unwrap();
        fixture_git(&executable, &root.0, &["add", "--force", "--", "."]).await;
        let policy = SandboxPolicy::default_for_workspace(&workspace).unwrap();
        let (status, diff) = project_git_review(&policy, true).await.unwrap();
        assert!(status.contains("normal.txt") && diff.contains("visible-staged"));
        for secret in [
            "synthetic-secret",
            "synthetic-environment-credential",
            "outside-selected-project",
            "alias's file",
            ".lizi",
            ".env",
            "outside.txt",
        ] {
            assert!(
                !status.contains(secret) && !diff.contains(secret),
                "private Git path escaped its exclusions: {secret}"
            );
        }
        fs::write(workspace.join("normal.txt"), "visible-working\n").unwrap();
        let (_, diff) = project_git_review(&policy, false).await.unwrap();
        assert!(diff.contains("visible-working"));

        // Git's clean filter could execute an arbitrary process during diff.
        // Reject the repository before running any working-tree commands.
        use std::io::Write;
        let mut config = fs::OpenOptions::new()
            .append(true)
            .open(root.0.join(".git/config"))
            .unwrap();
        writeln!(
            config,
            "\n[filter \"unsafe\"]\n\tclean = dangerous-fixture-command"
        )
        .unwrap();
        let result = project_git_review(&policy, false).await.unwrap_err();
        assert!(result
            .to_string()
            .contains("non-standard local configuration"));
    }

    #[test]
    fn project_git_review_only_allows_inert_checkout_configuration() {
        for key in [
            "include.path",
            "includeif.gitdir.path",
            "filter.x.process",
            "filter.x.clean",
            "diff.x.command",
            "diff.x.textconv",
            "core.worktree",
            "extensions.partialclone",
            "remote.origin.promisor",
            "credential.helper",
        ] {
            assert!(!allowed_config(key), "unsafe Git configuration: {key}");
        }
        for key in [
            "core.repositoryformatversion",
            "core.symlinks",
            "core.fsmonitor",
            "remote.origin.url",
            "remote.origin.fetch",
            "branch.main.merge",
        ] {
            assert!(
                allowed_config(key),
                "ordinary config unexpectedly rejected: {key}"
            );
        }
    }
}
