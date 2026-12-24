use ignore::WalkBuilder;
use regex::Regex;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const MAX_REPO_MAP_TOKENS: usize = 1500;

const MESSAGE_OVERHEAD: usize = 4;
const OPEN: &str = "<lizi_working_set>\n## Repository public signatures\nUse these navigation hints to locate files. Check source before editing.\n";
const CLOSE: &str = "</lizi_working_set>";
const MAX_ENTRIES: usize = 12_000;
const MAX_SOURCE_FILES: usize = 512;
const MAX_FILE_BYTES: usize = 128 * 1024;
const MAX_READ_BYTES: usize = 4 * 1024 * 1024;
const MAX_SIGNATURE_BYTES: usize = 240;
const MAX_FILE_SIGNATURES: usize = 16;

#[derive(Debug, Clone)]
pub struct RepoMap {
    text: String,
}

impl RepoMap {
    /// Scan the selected workspace once. Charge every UTF-8 byte as a token so
    /// the limit remains conservative for CJK paths, punctuation and identifiers.
    pub fn build(workspace: &Path, max_tokens: usize) -> Option<Self> {
        let budget = max_tokens
            .min(MAX_REPO_MAP_TOKENS)
            .saturating_sub(MESSAGE_OVERHEAD);
        if budget <= OPEN.len() + CLOSE.len() {
            return None;
        }
        let root = workspace.canonicalize().ok()?;
        if !root.is_dir() {
            return None;
        }
        let mut files = source_files(&root);
        files.sort_by(|first, second| first.0.cmp(&second.0));
        let mut text = String::from(OPEN);
        let mut scanned_bytes = 0usize;
        for (display, path, language) in files.into_iter().take(MAX_SOURCE_FILES) {
            let remaining = MAX_READ_BYTES.saturating_sub(scanned_bytes);
            if text.len() + CLOSE.len() >= budget || remaining == 0 {
                break;
            }
            let Some(source) = read_source(
                &root,
                &path,
                remaining.min(MAX_FILE_BYTES),
                &mut scanned_bytes,
            ) else {
                continue;
            };
            let mut added_header = false;
            for signature in signatures(&source, language) {
                let overhead = if added_header { 0 } else { display.len() + 2 };
                if text.len() + overhead + signature.len() + 3 + CLOSE.len() > budget {
                    continue;
                }
                if !added_header {
                    text.push_str(&display);
                    text.push_str(":\n");
                    added_header = true;
                }
                text.push_str("  ");
                text.push_str(&signature);
                text.push('\n');
            }
        }
        if text.len() == OPEN.len() {
            return None;
        }
        text.push_str(CLOSE);
        Some(Self { text })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn token_upper_bound(&self) -> usize {
        self.text.len() + MESSAGE_OVERHEAD
    }
}

#[derive(Clone, Copy)]
enum Language {
    Rust,
    Javascript,
    Python,
    Go,
}

impl Language {
    fn for_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "rs" => Some(Self::Rust),
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Some(Self::Javascript),
            "py" | "pyi" => Some(Self::Python),
            "go" => Some(Self::Go),
            _ => None,
        }
    }

    fn declaration(self) -> &'static Regex {
        static RUST: LazyLock<Regex> = LazyLock::new(|| {
            pattern(
                r"^[ \t]*pub[ \t]+(?:(?:async|const|unsafe|extern)[ \t]+)*fn[ \t]+(?:r#)?[\p{XID_Start}_]\p{XID_Continue}*|^[ \t]*pub[ \t]+(?:struct|enum|trait|type|union|mod|const|static(?:[ \t]+mut)?)[ \t]+(?:r#)?[\p{XID_Start}_]\p{XID_Continue}*",
            )
        });
        static JS: LazyLock<Regex> = LazyLock::new(|| {
            pattern(
                r"^[ \t]*export[ \t]+(?:default[ \t]+)?(?:(?:declare|async|abstract)[ \t]+)*(?:function[ \t]*\*?|class|interface|type|enum|namespace|const|let|var)[ \t]+[\p{XID_Start}_$][\p{XID_Continue}$]*",
            )
        });
        static PYTHON: LazyLock<Regex> = LazyLock::new(|| {
            pattern(
                r"^(?:(?:async[ \t]+)?def|class)[ \t]+\p{XID_Start}\p{XID_Continue}*|^[A-Z][A-Z0-9_]*[ \t]*[:=]",
            )
        });
        static GO: LazyLock<Regex> = LazyLock::new(|| {
            pattern(r"^[ \t]*(?:func|type|var|const)[ \t]+\p{Lu}\p{XID_Continue}*")
        });
        match self {
            Self::Rust => &RUST,
            Self::Javascript => &JS,
            Self::Python => &PYTHON,
            Self::Go => &GO,
        }
    }

    fn non_code(self) -> &'static Regex {
        static RUST: LazyLock<Regex> = LazyLock::new(|| {
            pattern(
                r#"(?s)//[^\r\n]*|/\*|\b(?:b|c)?r#*"|"(?:\\.|[^"\\])*"|'(?:\\(?:u\{[0-9a-fA-F_]+\}|.)|[^'\r\n\\])'"#,
            )
        });
        static BRACES: LazyLock<Regex> = LazyLock::new(|| {
            pattern(
                r#"(?s)/\*.*?\*/|//[^\r\n]*|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\x60(?:\\.|[^\\\x60])*\x60"#,
            )
        });
        static PYTHON: LazyLock<Regex> = LazyLock::new(|| {
            pattern(
                r#"(?s)#[^\r\n]*|"""(?:\\.|.)*?"""|'''(?:\\.|.)*?'''|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'"#,
            )
        });
        match self {
            Self::Rust => &RUST,
            Self::Python => &PYTHON,
            Self::Javascript | Self::Go => &BRACES,
        }
    }
}

fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("static repo-map pattern")
}

fn source_files(root: &Path) -> Vec<(String, PathBuf, Language)> {
    let mut walk = WalkBuilder::new(root);
    walk.standard_filters(false)
        .hidden(true)
        .parents(false)
        .git_ignore(true)
        .require_git(false)
        .follow_links(false)
        .sort_by_file_path(Path::cmp)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            let name = entry.file_name().to_string_lossy();
            !excluded_name(&name)
                && fs::symlink_metadata(entry.path()).is_ok_and(|metadata| !is_link(&metadata))
        });

    walk.build()
        .take(MAX_ENTRIES)
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter_map(|entry| {
            let path = entry.into_path();
            let language = Language::for_path(&path)?;
            let relative = path.strip_prefix(root).ok()?.to_str()?;
            if relative.chars().any(char::is_control) {
                return None;
            }
            let display = if cfg!(windows) {
                relative.replace('\\', "/")
            } else {
                relative.to_owned()
            };
            Some((display, path, language))
        })
        .collect()
}

fn excluded_name(name: &str) -> bool {
    [
        ".git",
        ".lizi",
        ".hg",
        ".svn",
        ".venv",
        ".next",
        ".nuxt",
        ".cache",
        "target",
        "build",
        "dist",
        "out",
        "coverage",
        "node_modules",
        "vendor",
        "bower_components",
        "__pycache__",
        "venv",
    ]
    .iter()
    .any(|excluded| excluded.eq_ignore_ascii_case(name))
}

#[cfg(windows)]
fn is_link(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const REPARSE_POINT: u32 = 0x400;
    metadata.file_type().is_symlink() || metadata.file_attributes() & REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_link(metadata: &Metadata) -> bool {
    metadata.file_type().is_symlink()
}

fn read_source(root: &Path, path: &Path, max_bytes: usize, scanned: &mut usize) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || is_link(&meta) || meta.len() > max_bytes as u64 {
        return None;
    }
    let resolved = path.canonicalize().ok()?;
    if !resolved.starts_with(root) {
        return None;
    }
    let mut contents = Vec::with_capacity(meta.len() as usize);
    let outcome = File::open(resolved)
        .ok()?
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut contents);
    *scanned += contents.len();
    if outcome.is_err() || contents.len() > max_bytes || contents.contains(&0) {
        return None;
    }
    String::from_utf8(contents).ok()
}

fn mask_non_code(source: &str, language: Language) -> String {
    let mut bytes = source.as_bytes().to_vec();
    let mut offset = 0;
    while let Some(found) = language.non_code().find_at(source, offset) {
        let end = if matches!(language, Language::Rust) && found.as_str() == "/*" {
            rust_comment_end(source, found.end())
        } else if matches!(language, Language::Rust) && found.as_str().starts_with(['r', 'b', 'c'])
        {
            let hashes = found.as_str().bytes().filter(|byte| *byte == b'#').count();
            let delimiter = format!("\"{}", "#".repeat(hashes));
            source[found.end()..]
                .find(&delimiter)
                .map_or(source.len(), |end| found.end() + end + delimiter.len())
        } else {
            found.end()
        };
        for byte in &mut bytes[found.start()..end] {
            if !matches!(*byte, b'\r' | b'\n') {
                *byte = b' ';
            }
        }
        offset = end;
    }
    String::from_utf8(bytes).expect("mask does not split UTF-8")
}

fn rust_comment_end(source: &str, start: usize) -> usize {
    static COMMENT: LazyLock<Regex> = LazyLock::new(|| pattern(r"/\*|\*/"));
    let mut depth = 1;
    for token in COMMENT.find_iter(&source[start..]) {
        if token.as_str() == "/*" {
            depth += 1;
        } else {
            depth -= 1;
            if depth == 0 {
                return start + token.end();
            }
        }
    }
    source.len()
}

#[derive(Default)]
struct Nesting {
    parens: usize,
    brackets: usize,
    braces: usize,
}

impl Nesting {
    fn top_level(&self) -> bool {
        self.parens == 0 && self.brackets == 0 && self.braces == 0
    }

    fn advance(&mut self, ch: char) {
        match ch {
            '(' => self.parens += 1,
            ')' => self.parens = self.parens.saturating_sub(1),
            '[' => self.brackets += 1,
            ']' => self.brackets = self.brackets.saturating_sub(1),
            '{' => self.braces += 1,
            '}' => self.braces = self.braces.saturating_sub(1),
            _ => {}
        }
    }
}

fn signatures(source: &str, language: Language) -> Vec<String> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let masked = mask_non_code(source, language);
    let mut nesting = Nesting::default();
    let mut offset = 0;
    let mut result = Vec::new();
    for line in masked.split_inclusive('\n') {
        if nesting.top_level() {
            let line_without_end = line.trim_end_matches(['\r', '\n']);
            if let Some(declaration) = language.declaration().find(line_without_end) {
                let end = declaration.end();
                let header = &masked[offset..];
                if let Some(formatted) = signature_header(header, end, language) {
                    result.push(formatted);
                    if result.len() == MAX_FILE_SIGNATURES {
                        break;
                    }
                }
            }
        }
        for ch in line.chars() {
            nesting.advance(ch);
        }
        offset += line.len();
    }
    result
}

fn signature_header(text: &str, name_end: usize, language: Language) -> Option<String> {
    let mut nested = Nesting::default();
    let mut angles = 0usize;
    let mut end = name_end;
    // Suppress initializers and implementation bodies, including inline ones.
    let head = &text[..name_end];
    if matches!(language, Language::Python) && head.ends_with('=') {
        end = name_end - 1;
    } else {
        for (offset, ch) in text[name_end..].char_indices() {
            let absolute = name_end + offset;
            if absolute >= MAX_SIGNATURE_BYTES {
                return None;
            }
            if nested.top_level()
                && angles == 0
                && (matches!(ch, '\n' | '\r' | '{' | '=' | ';')
                    || (matches!(language, Language::Python) && ch == ':'))
            {
                break;
            }
            if matches!(language, Language::Rust | Language::Javascript) && nested.top_level() {
                match ch {
                    '<' => angles += 1,
                    '>' => angles = angles.saturating_sub(1),
                    _ => {}
                }
            }
            nested.advance(ch);
            end = absolute + ch.len_utf8();
        }
    }
    let rendered = text[..end].split_whitespace().collect::<Vec<_>>().join(" ");
    (rendered.len() <= MAX_SIGNATURE_BYTES && !rendered.chars().any(char::is_control))
        .then_some(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ContextCompiler;
    use lizi_protocol::{new_id, Message};

    struct Workspace(PathBuf);

    impl Workspace {
        fn new() -> Self {
            let root = std::env::temp_dir().join(new_id("lizi_repo_map_test"));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn write(&self, path: &str, source: impl AsRef<[u8]>) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
        }
    }

    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn maps_public_top_level_signatures_across_languages_in_path_order() {
        let workspace = Workspace::new();
        workspace.write(
            "目录/router.rs",
            r####"
pub const PUBLIC_NAME: &str = "secret value";
pub fn visible<'a>(
    name: &'a str,
) -> &'a str {
    name
}
pub(crate) fn restricted() {}
mod internal {
pub fn nested() {}
}
const FILLER: &str = r###"
pub fn from_a_literal() {}
"###;
/* outer /* inner */
pub fn from_a_comment() {}
*/
"####,
        );
        workspace.write("a.ts", "export interface Request { method: string }\nexport async function send(input: Request): Promise<void> {}\nfunction hidden() {}\n");
        workspace.write(
            "a/one.js",
            "export function greet(name) { return 'private body'; }\n",
        );
        workspace.write("helpers.py", "\"\"\"\ndef pretend():\n    pass\n\"\"\"\nclass Client:\n    def internal(self):\n        pass\nasync def fetch(\n    query: str,\n) -> str:\n    return query\ndef _private():\n    pass\n");
        workspace.write("pkg/handler.go", "package handler\nfunc Handle(name string) error { return nil }\ntype Route struct { Name string }\nfunc private() {}\n");

        let map = RepoMap::build(&workspace.0, MAX_REPO_MAP_TOKENS).unwrap();
        let text = map.as_str();
        for expected in [
            "a.ts:\n",
            "a/one.js:\n",
            "目录/router.rs:\n",
            "pub const PUBLIC_NAME: &str",
            "pub fn visible<'a>( name: &'a str, ) -> &'a str",
            "export interface Request",
            "export async function send(input: Request): Promise<void>",
            "export function greet(name)",
            "class Client",
            "async def fetch( query: str, ) -> str",
            "func Handle(name string) error",
            "type Route struct",
        ] {
            assert!(text.contains(expected), "missing {expected:?}: {text}");
        }
        for hidden in [
            "secret value",
            "private body",
            "restricted",
            "nested",
            "from_a_literal",
            "from_a_comment",
            "hidden",
            "pretend",
            "internal",
            "_private",
            "func private",
        ] {
            assert!(!text.contains(hidden), "unexpected {hidden:?}: {text}");
        }
        assert!(text.find("a.ts:").unwrap() < text.find("a/one.js:").unwrap());
        assert!(text.find("helpers.py:").unwrap() < text.find("目录/router.rs:").unwrap());
        assert_eq!(
            text,
            RepoMap::build(&workspace.0, MAX_REPO_MAP_TOKENS)
                .unwrap()
                .as_str()
        );
    }

    #[test]
    fn nested_ignores_binary_and_build_directories_are_excluded() {
        let workspace = Workspace::new();
        workspace.write(".gitignore", "*.skip.rs\nignored/\n");
        workspace.write("nested/.gitignore", "!visible.skip.rs\nprivate.rs\n");
        workspace.write("nested/visible.skip.rs", "pub fn visible() {}");
        workspace.write("nested/private.rs", "pub fn private() {}");
        workspace.write("top.skip.rs", "pub fn ignored_root() {}");
        workspace.write("ignored/code.rs", "pub fn ignored_directory() {}");
        workspace.write("nested/target/app.rs", "pub fn generated() {}");
        workspace.write("nested/build/app.rs", "pub fn compiled() {}");
        workspace.write("node_modules/module.js", "export function dependency() {}");
        workspace.write(".lizi/state.py", "def hidden_session():\n    pass");
        workspace.write("binary.rs", b"pub fn binary() {}\x00");
        workspace.write("bad_utf8.rs", b"pub fn bad_encoding() {}\xff");
        let mut too_large = b"pub fn huge() {}\n".to_vec();
        too_large.resize(MAX_FILE_BYTES + 1, b' ');
        workspace.write("large.rs", too_large);
        let map = RepoMap::build(&workspace.0, MAX_REPO_MAP_TOKENS).unwrap();
        assert_eq!(
            map.as_str(),
            format!("{OPEN}nested/visible.skip.rs:\n  pub fn visible()\n{CLOSE}")
        );
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_files_and_symbolic_directories_are_ignored() {
        use std::os::unix::fs::symlink;
        let project = Workspace::new();
        let outside = Workspace::new();
        outside.write("foreign.rs", "pub fn foreign() {}");
        project.write("inside.rs", "pub fn inside() {}");
        symlink(outside.0.join("foreign.rs"), project.0.join("linked.rs")).unwrap();
        symlink(&outside.0, project.0.join("linked_dir")).unwrap();
        let map = RepoMap::build(&project.0, MAX_REPO_MAP_TOKENS).unwrap();
        assert_eq!(
            map.as_str(),
            format!("{OPEN}inside.rs:\n  pub fn inside()\n{CLOSE}")
        );
    }

    #[test]
    fn map_has_a_conservative_budget_and_never_changes_the_immutable_prefix() {
        let workspace = Workspace::new();
        for index in 0..24 {
            workspace.write(
                &format!("中文模块/{index:02}.rs"),
                format!("pub fn 功能{index}(参数: &str) -> &str {{ 参数 }}\n"),
            );
        }
        let bounded = RepoMap::build(&workspace.0, 240).unwrap();
        assert!(bounded.token_upper_bound() <= 240);
        assert!(bounded.as_str().ends_with(CLOSE));
        assert!(bounded.as_str().contains("中文模块/00.rs"));
        assert!(!bounded.as_str().contains("中文模块/23.rs"));
        assert!(
            RepoMap::build(&workspace.0, usize::MAX)
                .unwrap()
                .token_upper_bound()
                <= 1500
        );

        let mut compiler = ContextCompiler::new("Stable system message", 4000);
        compiler.push_message(Message::user("Inspect the repository."));
        let before = compiler.compile(&[]);
        let cost = bounded.token_upper_bound();
        compiler.set_repo_map(Some(bounded));
        let after = compiler.compile(&[]);
        assert_eq!(before.immutable_prefix, after.immutable_prefix);
        assert_eq!(before.prefix_hash, after.prefix_hash);
        assert_eq!(after.estimated_tokens - before.estimated_tokens, cost);
        assert!(after.messages[0]
            .content
            .contains("Repository public signatures"));
        assert_eq!(
            after.messages.last().unwrap().content,
            "Inspect the repository."
        );
        compiler.set_repo_map(None);
        assert_eq!(
            compiler.compile(&[]).estimated_tokens,
            before.estimated_tokens
        );
    }
}
