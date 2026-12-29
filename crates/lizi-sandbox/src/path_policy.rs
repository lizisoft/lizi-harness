use crate::SandboxPolicy;
use anyhow::{anyhow, Context, Result};
use same_file::Handle;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Git pathspec for omitting Lizi's private control directories from status and diff.
pub const PRIVATE_GIT_PATHSPEC: &str = ":(exclude,icase,glob)**/.lizi/**";

/// Resolve search paths against one snapshot of the workspace's private files.
pub struct WorkspaceSearchPolicy {
    root: PathBuf,
    physical_root: PathBuf,
    private: OnceLock<Result<PrivatePaths, String>>,
}

impl WorkspaceSearchPolicy {
    /// Private files (including aliases) are outside a verifier's scope.
    /// Permission errors and paths we cannot classify must still be reported.
    pub fn verification_path(&self, path: &Path) -> Result<Option<PathBuf>> {
        match self.resolve_path(path) {
            Ok(resolved) => Ok(Some(resolved)),
            Err(error) if error.is::<PrivateWorkspacePath>() => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn resolve_path(&self, path: &Path) -> Result<PathBuf> {
        self.resolve(path, true)
    }

    fn resolve(&self, path: &Path, searching: bool) -> Result<PathBuf> {
        let path = workspace_candidate(&self.root, path, searching)?;
        let resolved = resolve_confined(&self.physical_root, &path, searching)?;
        self.check_alias(&resolved, searching)?;
        Ok(resolved)
    }

    fn check_alias(&self, resolved: &Path, searching: bool) -> Result<()> {
        // Also catch aliases of private files pointed to by a control directory
        // or config symlink in an ancestor of the resolved path.
        check_control_alias(&self.physical_root, resolved, searching)?;
        if resolved.starts_with(&self.physical_root) {
            for dir in resolved
                .ancestors()
                .skip(1)
                .take_while(|dir| *dir != self.physical_root)
            {
                check_control_alias(dir, resolved, searching)?;
            }
        }
        let private = self
            .private
            .get_or_init(|| {
                PrivatePaths::discover(&self.physical_root).map_err(|err| err.to_string())
            })
            .as_ref()
            .map_err(|err| anyhow!("{err}"))?;
        if private
            .aliases
            .iter()
            .any(|alias| resolved.starts_with(alias))
        {
            return Err(private_path());
        }
        if has_multiple_links(resolved)? {
            let identity =
                Handle::from_path(resolved).context("cannot verify workspace file identity")?;
            if private.files.contains(&identity) {
                return Err(private_path());
            }
        }
        Ok(())
    }
}

impl SandboxPolicy {
    /// Resolve a workspace file, including its existing ancestors, before checking
    /// confinement and the private configuration path.
    pub fn resolve_workspace_path(&self, path: impl AsRef<Path>) -> Result<PathBuf> {
        self.resolve_workspace_path_with_control_reads(path.as_ref(), false)
    }

    /// Allow reading explicitly exposed workspace skills and user uploads.
    /// All other private control paths remain blocked, including aliases.
    pub fn resolve_workspace_read_path(&self, path: impl AsRef<Path>) -> Result<PathBuf> {
        self.resolve_workspace_path_with_control_reads(path.as_ref(), true)
    }

    fn resolve_workspace_path_with_control_reads(
        &self,
        path: &Path,
        read_control: bool,
    ) -> Result<PathBuf> {
        let root = normalize_lexical(&self.workspace_root);
        let path = workspace_candidate(&root, path, !read_control)?;
        let Some(physical_root) = physical_root(&root)? else {
            return Ok(path);
        };
        let resolved = resolve_confined(&physical_root, &path, !read_control)?;
        WorkspaceSearchPolicy {
            root,
            physical_root,
            private: OnceLock::new(),
        }
        .check_alias(&resolved, !read_control)?;
        Ok(resolved)
    }

    /// Search omits the control directory altogether, including aliases into it.
    pub fn resolve_workspace_search_path(&self, path: &Path) -> Result<PathBuf> {
        self.workspace_search_policy()?.resolve_path(path)
    }

    pub fn workspace_search_policy(&self) -> Result<WorkspaceSearchPolicy> {
        let root = normalize_lexical(&self.workspace_root);
        let physical_root = physical_root(&root)?.context("workspace root does not exist")?;
        Ok(WorkspaceSearchPolicy {
            root,
            physical_root,
            private: OnceLock::new(),
        })
    }

    // This validates literal path arguments. The supported host shells can also
    // synthesize paths dynamically, so their filesystem access is not confined here.
    pub(crate) fn validate_command_paths(&self, command: &str) -> Result<()> {
        let root = normalize_lexical(&self.workspace_root);
        let mut search = None;
        for word in command_words(command) {
            if word == PRIVATE_GIT_PATHSPEC {
                continue;
            }
            let separators = word.replace('\\', "/");
            let path = Path::new(&separators);
            deny_private_components(path, true)?;
            for segment in separators.split_whitespace() {
                deny_private_components(Path::new(segment), true)?;
            }
            let candidate = normalize_lexical(&root.join(path));
            deny_private_components(&candidate, true)?;
            if !candidate.exists() {
                continue;
            }
            if let Ok(resolved) = candidate.canonicalize() {
                deny_private_components(&resolved, true)?;
                if search.is_none() {
                    search = Some(self.workspace_search_policy()?);
                }
                search
                    .as_ref()
                    .expect("path policy initialized")
                    .check_alias(&resolved, true)?;
            }
        }
        Ok(())
    }
}

fn command_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for ch in command.chars() {
        match quote {
            Some(end) if ch == end => quote = None,
            Some(_) => word.push(ch),
            None if matches!(ch, '\'' | '"') => quote = Some(ch),
            None if ch.is_whitespace()
                || matches!(
                    ch,
                    ';' | '&' | '|' | '<' | '>' | '=' | '(' | ')' | '{' | '}' | ','
                ) =>
            {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            None => word.push(ch),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn physical_root(root: &Path) -> Result<Option<PathBuf>> {
    match root.canonicalize() {
        Ok(root) => Ok(Some(root)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("cannot resolve the workspace root"),
    }
}

fn workspace_candidate(root: &Path, path: &Path, searching: bool) -> Result<PathBuf> {
    let normalized = normalize_lexical(&root.join(path));
    if !normalized.starts_with(root) {
        return Err(workspace_escape(path));
    }
    deny_private_components(&normalized, searching)?;
    #[cfg(windows)]
    if normalized.components().any(|component| {
        matches!(component,
        Component::Normal(name) if name.as_encoded_bytes().contains(&b':'))
    }) {
        return Err(anyhow!(
            "sandbox violation: alternate data stream paths are unavailable"
        ));
    }
    Ok(normalized)
}

fn resolve_confined(root: &Path, path: &Path, searching: bool) -> Result<PathBuf> {
    let resolved = resolve_existing_ancestor(path)
        .with_context(|| format!("cannot resolve workspace path '{}'", path.display()))?;
    if !resolved.starts_with(root) {
        return Err(workspace_escape(path));
    }
    deny_private_components(&resolved, searching)?;
    Ok(resolved)
}

#[derive(Default)]
struct PrivatePaths {
    files: HashSet<Handle>,
    aliases: Vec<PathBuf>,
}

impl PrivatePaths {
    fn discover(root: &Path) -> Result<Self> {
        let mut private = Self::default();
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) if error.kind() == ErrorKind::PermissionDenied && dir != root => {
                    continue
                }
                Err(error) => return Err(error).context("cannot inspect workspace directories"),
            };
            for entry in entries {
                let entry = entry.context("cannot inspect workspace directory entry")?;
                let kind = entry
                    .file_type()
                    .context("cannot inspect workspace file type")?;
                if matches_name(&entry.file_name(), ".lizi") {
                    private.add_control_directory(&entry.path())?;
                } else if kind.is_dir() && !is_directory_link(&entry)? {
                    // The physical workspace already covers in-workspace link destinations.
                    pending.push(entry.path());
                }
            }
        }
        Ok(private)
    }

    fn add_control_directory(&mut self, path: &Path) -> Result<()> {
        let dir = match path.canonicalize() {
            Ok(dir) if dir.is_dir() => dir,
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("cannot resolve private workspace directory"),
        };
        let mut pending = vec![dir.clone()];
        while let Some(current) = pending.pop() {
            for entry in
                fs::read_dir(current).context("cannot inspect private workspace directory")?
            {
                let entry = entry.context("cannot inspect private workspace entry")?;
                let path = entry.path();
                let suffix = path.strip_prefix(&dir).expect("entry in control directory");
                let private =
                    deny_private_components(&Path::new(".lizi").join(suffix), false).is_err();
                let kind = entry.file_type()?;
                let link = is_directory_link(&entry)?;
                if private && link {
                    if let Ok(target) = path.canonicalize() {
                        self.aliases.push(target);
                    }
                }
                if kind.is_dir() && !link {
                    pending.push(path);
                } else if private && path.is_file() && has_multiple_links(&path)? {
                    match Handle::from_path(path) {
                        Ok(identity) => {
                            self.files.insert(identity);
                        }
                        Err(error) if error.kind() == ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(error).context("cannot verify private file identity")
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn check_control_alias(dir: &Path, path: &Path, searching: bool) -> Result<()> {
    let control = dir.join(".lizi");
    let Ok(control) = control.canonicalize() else {
        return Ok(());
    };
    if let Ok(suffix) = path.strip_prefix(&control) {
        if deny_private_components(&Path::new(".lizi").join(suffix), searching).is_err() {
            return Err(private_path());
        }
    }
    // The control directory itself or a private file inside it may be a link.
    // Comparing canonical targets prevents direct aliases to those files.
    for entry in fs::read_dir(&control).into_iter().flatten() {
        let entry = entry?;
        if deny_private_components(&Path::new(".lizi").join(entry.file_name()), false).is_err()
            && entry
                .path()
                .canonicalize()
                .is_ok_and(|control_path| path.starts_with(control_path))
        {
            return Err(private_path());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_directory_link(entry: &fs::DirEntry) -> std::io::Result<bool> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    Ok(entry.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

#[cfg(not(windows))]
fn is_directory_link(entry: &fs::DirEntry) -> std::io::Result<bool> {
    Ok(entry.file_type()?.is_symlink())
}

pub fn has_multiple_links(path: &Path) -> Result<bool> {
    let metadata = match path.metadata() {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("cannot inspect workspace path"),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(metadata.nlink() > 1)
    }
    #[cfg(windows)]
    {
        use std::mem::MaybeUninit;
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };

        let _ = metadata;
        let file = fs::OpenOptions::new()
            .access_mode(0)
            .open(path)
            .context("cannot inspect workspace file link count")?;
        let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
        // The handle remains open through the call and success initializes info.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
            return Err(std::io::Error::last_os_error())
                .context("cannot inspect workspace file link count");
        }
        Ok(unsafe { info.assume_init() }.nNumberOfLinks > 1)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = metadata;
        Ok(true)
    }
}

fn workspace_escape(path: &Path) -> anyhow::Error {
    anyhow!(
        "sandbox violation: path '{}' escapes workspace root",
        path.display()
    )
}

#[derive(Debug)]
struct PrivateWorkspacePath;
impl std::fmt::Display for PrivateWorkspacePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sandbox violation: workspace path is private")
    }
}
impl std::error::Error for PrivateWorkspacePath {}

fn private_path() -> anyhow::Error {
    anyhow::Error::new(PrivateWorkspacePath)
}

pub(super) fn deny_private_components(path: &Path, searching: bool) -> Result<()> {
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            continue;
        };
        if name
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with(".lizi-native-recovery-")
            || name
                .to_string_lossy()
                .to_ascii_lowercase()
                .starts_with(".lizi-native-publish-")
        {
            return Err(private_path());
        }
        if matches_name(name, ".lizi") {
            let explicitly_exposed = components.peek().is_some_and(|component| {
                matches!(component, Component::Normal(name) if
                    ["skills", "uploads", "scratch"].iter().any(|allowed| matches_name(name, allowed)))
            });
            if searching || !explicitly_exposed {
                return Err(private_path());
            }
        }
    }
    Ok(())
}

fn matches_name(name: &OsStr, expected: &str) -> bool {
    name.to_str().is_some_and(|name| {
        // Win32 ignores final dots and spaces in unprefixed paths and accepts alternate
        // stream names after a colon. Treat these spellings as private on all platforms.
        let base = name
            .split(':')
            .next()
            .unwrap_or(name)
            .trim_end_matches(['.', ' ']);
        base.eq_ignore_ascii_case(expected)
    })
}

fn resolve_existing_ancestor(path: &Path) -> std::io::Result<PathBuf> {
    let mut probe = path;
    loop {
        match fs::canonicalize(probe) {
            Ok(real) => {
                let suffix = path.strip_prefix(probe).expect("probe is an ancestor");
                return Ok(if suffix.as_os_str().is_empty() {
                    real
                } else {
                    real.join(suffix)
                });
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if fs::symlink_metadata(probe).is_ok() {
                    // An existing broken link cannot be treated as an ordinary new target.
                    return Err(error);
                }
                match probe.parent() {
                    Some(parent) if parent != probe => probe = parent,
                    _ => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
}

pub(super) fn normalize_lexical(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_private_config_through_aliases_and_does_not_exclude_ordinary_files() {
        let root = std::env::temp_dir().join(lizi_protocol::new_id("lizi_private_path"));
        let private = root.join(".lizi");
        fs::create_dir_all(&private).unwrap();
        fs::write(private.join("config.json"), "synthetic fixture").unwrap();
        fs::write(private.join("private-note.txt"), "synthetic fixture").unwrap();
        fs::write(root.join("public.txt"), "public").unwrap();
        fs::hard_link(private.join("config.json"), root.join("linked.json")).unwrap();
        let nested = root.join("project/.LIZI");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("CONFIG.JSON"), "synthetic fixture").unwrap();
        fs::hard_link(nested.join("CONFIG.JSON"), root.join("nested alias.json")).unwrap();
        fs::hard_link(root.join("public.txt"), root.join("public-copy.txt")).unwrap();
        fs::write(root.join("independent.txt"), "public").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&private, root.join("alias")).unwrap();
        #[cfg(windows)]
        {
            let mut command = std::process::Command::new("cmd.exe");
            crate::strip_sensitive_process_env(&mut command);
            let result = command
                .current_dir(&root)
                .args(["/D", "/C", "mklink", "/J", "alias", ".lizi"])
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "could not prepare the synthetic junction"
            );
        }

        let policy = SandboxPolicy::default_for_workspace(&root).unwrap();
        let search = policy.workspace_search_policy().unwrap();
        assert!(search.resolve_path(Path::new("independent.txt")).is_ok());
        assert!(search.private.get().is_some());
        assert!(search.resolve_path(Path::new("public-copy.txt")).is_ok());
        assert!(search.private.get().is_some());
        assert!(search.resolve_path(Path::new("nested alias.json")).is_err());
        assert!(policy.resolve_workspace_path("public.txt").is_ok());
        assert!(policy
            .resolve_workspace_path(".lizi/private-note.txt")
            .is_err());
        for path in [
            ".lizi/config.json",
            ".LIZI/config.json",
            ".lizi/config.json ",
            ".lizi/config.json:alternate",
            "linked.json",
            "project/.LIZI/CONFIG.JSON",
            "nested alias.json",
        ] {
            assert!(policy.resolve_workspace_path(path).is_err(), "{path}");
        }

        for command in [
            "Get-Content 'project\\.LIZI\\CONFIG.JSON'",
            "Remove-Item .lizi -Recurse",
            "cat 'nested alias.json'",
            "sh -c 'cat .lizi/config.json'",
        ] {
            assert!(policy.validate_command(command).is_err(), "{command}");
        }
        assert!(policy.validate_command("cat public-copy.txt").is_ok());
        assert!(policy
            .validate_command(&format!("git diff -- . '{PRIVATE_GIT_PATHSPEC}'"))
            .is_ok());

        #[cfg(any(unix, windows))]
        {
            assert!(policy.resolve_workspace_path("alias/config.json").is_err());
            assert!(policy
                .resolve_workspace_search_path(&policy.workspace_root.join("alias"))
                .is_err());
            assert!(policy
                .resolve_workspace_search_path(
                    &policy.workspace_root.join("alias/private-note.txt")
                )
                .is_err());
        }

        let control_workspace = SandboxPolicy::default_for_workspace(&private).unwrap();
        assert!(control_workspace
            .resolve_workspace_path("config.json")
            .is_err());
        let _ = fs::remove_dir_all(root);
    }
}
