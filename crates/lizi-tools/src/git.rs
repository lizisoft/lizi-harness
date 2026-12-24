use anyhow::{anyhow, ensure, Context, Result};
use lizi_sandbox::{strip_sensitive_process_env, SandboxPolicy, PRIVATE_GIT_PATHSPEC};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;
use tokio::process::Command;

/// Find changed Git paths that resolve to private files through workspace aliases.
/// Include `PRIVATE_GIT_PATHSPEC` alongside these exclusions to hide deleted private paths too.
pub async fn git_private_pathspecs(policy: &SandboxPolicy) -> Result<Vec<OsString>> {
    let root = &policy.workspace_root;
    // On Windows, status can observe stale directory metadata for a hard link
    // modified through another name. Check the paths selected by diff itself too.
    let (prefix, status, modified) = tokio::try_join!(
        git_stdout(root, &["rev-parse", "--show-prefix"]),
        git_stdout(
            root,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--no-renames",
                "--untracked-files=normal",
                "--",
                ".",
                PRIVATE_GIT_PATHSPEC,
            ],
        ),
        git_stdout(
            root,
            &[
                "diff", "--name-only", "-z", "--no-renames", "--no-ext-diff",
                "--no-textconv", "--submodule=short", "--", ".", PRIVATE_GIT_PATHSPEC,
            ],
        ),
    )?;
    let prefix = prefix
        .strip_suffix(b"\n")
        .context("invalid Git workspace prefix")?;
    let prefix = git_path(prefix)?;
    let paths = policy.workspace_search_policy()?;
    let mut excluded = BTreeSet::new();

    let mut names = BTreeSet::new();
    for entry in status
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
    {
        ensure!(entry.get(2) == Some(&b' '), "invalid Git status entry");
        names.insert(&entry[3..]);
    }
    names.extend(modified.split(|byte| *byte == 0).filter(|name| !name.is_empty()));
    for name in names {
        let repo_path = git_path(name)?;
        let relative = Path::new(&repo_path)
            .strip_prefix(&prefix)
            .context("Git status path is outside the workspace")?;
        if paths.resolve_path(relative).is_err() {
            let mut spec = OsString::from(":(top,exclude,literal)");
            spec.push(repo_path);
            excluded.insert(spec);
        }
    }

    Ok(excluded.into_iter().collect())
}

async fn git_stdout(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let mut git = Command::new("git");
    strip_sensitive_process_env(git.as_std_mut());
    git.args(["-c", "core.fsmonitor=false", "-c", "core.fscache=false", "--no-pager", "--no-optional-locks"])
        .args(args)
        .current_dir(root)
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(15), git.output())
        .await
        .context("Git workspace inspection timed out")?
        .context("could not start Git workspace inspection")?;
    if !output.status.success() {
        return Err(anyhow!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn git_path(bytes: &[u8]) -> Result<OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(OsString::from_vec(bytes.to_vec()))
    }
    #[cfg(not(unix))]
    {
        Ok(std::str::from_utf8(bytes).context("invalid UTF-8 Git path")?.into())
    }
}
