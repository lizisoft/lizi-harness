use super::*;
use ignore::WalkBuilder;
use lizi_sandbox::SandboxPolicy;
use std::fs;
use std::io::Read;
use std::path::Path;

const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024;

pub(super) struct SearchFilesTool;

#[async_trait]
impl Tool for SearchFilesTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search_files".into(),
            description: "Search workspace text files up to 2 MiB, respecting .gitignore and skipping .git, .lizi, target and node_modules.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Regex or plain text query" },
                    "max_matches": { "type": "integer", "description": "Maximum matches to return (default 50)" }
                },
                "required": ["query"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let query = args["query"].as_str().ok_or_else(|| anyhow!("missing 'query'"))?;
        let max_matches = args["max_matches"].as_u64().unwrap_or(50);
        let max_matches = usize::try_from(max_matches).unwrap_or(usize::MAX);
        search_files(ctx.sandbox.policy(), query, max_matches)
    }
}

fn search_files(policy: &SandboxPolicy, query: &str, max_matches: usize) -> Result<String> {
    let root = &policy.workspace_root;
    let re = Regex::new(query).or_else(|_| Regex::new(&regex::escape(query)))?;
    let mut matches = Vec::new();

    if max_matches > 0 {
        let search_policy = Arc::new(policy.workspace_search_policy()?);
        let mut walk = WalkBuilder::new(root);
        let directory_policy = search_policy.clone();
        walk.standard_filters(false)
            .git_ignore(true)
            .require_git(false)
            .follow_links(false)
            .filter_entry(move |entry| {
                if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_dir()) {
                    return true;
                }
                let name = entry.file_name().to_string_lossy();
                ![".git", "target", "node_modules"].iter().any(|excluded| name.eq_ignore_ascii_case(excluded))
                    && directory_policy.resolve_path(entry.path()).is_ok()
            });

        'files: for entry in walk.build().flatten() {
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let Ok(path) = search_policy.resolve_path(entry.path()) else {
                continue;
            };
            let Some(text) = read_searchable_text(&path) else {
                continue;
            };
            let relative_path = entry
                .path()
                .strip_prefix(root)
                .unwrap_or(entry.path())
                .to_string_lossy()
                .replace('\\', "/");
            for (index, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    matches.push(format!("{}:{}: {}", relative_path, index + 1, line.trim()));
                    if matches.len() == max_matches {
                        break 'files;
                    }
                }
            }
        }
    }

    if matches.is_empty() {
        Ok(format!("No matches found for '{}'.", query))
    } else {
        Ok(matches.join("\n"))
    }
}

fn read_searchable_text(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_SIZE {
        return None;
    }
    // Keep the size bound even if the file grows after reading its metadata.
    let mut contents = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_FILE_SIZE + 1).read_to_end(&mut contents).ok()?;
    if contents.len() > MAX_FILE_SIZE as usize || contents.contains(&0) {
        return None;
    }
    String::from_utf8(contents).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct SearchFixture(PathBuf);

    impl SearchFixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(lizi_protocol::new_id("lizi_search"));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn policy(&self) -> SandboxPolicy {
            SandboxPolicy::default_for_workspace(&self.0).unwrap()
        }

        fn write(&self, path: &str, contents: impl AsRef<[u8]>) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
    }

    impl Drop for SearchFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn search_honors_nested_gitignore_negations_and_fixed_directory_exclusions() {
        let fixture = SearchFixture::new();
        fixture.write(".gitignore", "*.tmp\n/root-only.txt\nblocked/\n");
        fixture.write("nested/.gitignore", "!allowed.tmp\nsecret.txt\n");
        fixture.write("regular.txt", "line 1\n  needle main  \n");
        fixture.write(".hidden.txt", "needle hidden\n");
        fixture.write("root-only.txt", "needle ignored\n");
        fixture.write("nested/root-only.txt", "needle anchored\n");
        fixture.write("nested/allowed.tmp", "needle negated\n");
        fixture.write("nested/secret.txt", "needle nested secret\n");
        fixture.write("ignore.tmp", "needle ignored\n");
        fixture.write("blocked/inside.txt", "needle ignored directory\n");
        fixture.write(".git/index.txt", "needle git\n");
        fixture.write("nested/.LIZI/CONFIG.JSON", "needle private\n");
        fixture.write("nested/target/out.txt", "needle build output\n");
        fixture.write("node_modules/dependency.txt", "needle dependency\n");

        let output = search_files(&fixture.policy(), "needle", 50).unwrap();
        let mut lines: Vec<_> = output.lines().collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            [
                ".hidden.txt:1: needle hidden",
                "nested/allowed.tmp:1: needle negated",
                "nested/root-only.txt:1: needle anchored",
                "regular.txt:2: needle main",
            ]
        );
    }

    #[test]
    fn search_skips_nul_invalid_utf8_and_files_over_two_mib() {
        let fixture = SearchFixture::new();
        fixture.write("contains-null.txt", b"needle\n\0");
        fixture.write("invalid-utf8.txt", b"needle\n\xff");

        let mut bytes = vec![b' '; MAX_FILE_SIZE as usize];
        bytes[..7].copy_from_slice(b"needle\n");
        fixture.write("exact-limit.txt", &bytes);
        bytes.push(b' ');
        fixture.write("too-large.txt", &bytes);

        assert_eq!(
            search_files(&fixture.policy(), "needle", 50).unwrap(),
            "exact-limit.txt:1: needle"
        );
    }

    #[test]
    fn search_keeps_relative_paths_line_numbers_and_the_match_limit() {
        let fixture = SearchFixture::new();
        fixture.write("nested/sample.txt", "skip\r\n  [first\r\n[second\r\n");

        assert_eq!(
            search_files(&fixture.policy(), "[", 1).unwrap(),
            "nested/sample.txt:2: [first"
        );
        assert_eq!(
            search_files(&fixture.policy(), "^skip", 50).unwrap(),
            "nested/sample.txt:1: skip"
        );
        assert_eq!(
            search_files(&fixture.policy(), "skip", 0).unwrap(),
            "No matches found for 'skip'."
        );
    }

    #[cfg(unix)]
    #[test]
    fn search_does_not_follow_file_or_directory_links() {
        use std::os::unix::fs::symlink;

        let workspace = SearchFixture::new();
        let outside = SearchFixture::new();
        outside.write("other.txt", "needle outside");
        symlink(outside.0.join("other.txt"), workspace.0.join("file-link")).unwrap();
        symlink(&outside.0, workspace.0.join("dir-link")).unwrap();
        workspace.write("inside.txt", "needle inside");

        assert_eq!(
            search_files(&workspace.policy(), "needle", 50).unwrap(),
            "inside.txt:1: needle inside"
        );
    }
}
