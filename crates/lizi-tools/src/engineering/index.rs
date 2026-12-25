use anyhow::{anyhow, bail, Context, Result};
use ignore::WalkBuilder;
use lizi_sandbox::SandboxPolicy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fs,
    hash::{Hash, Hasher},
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Instant, SystemTime},
};
use tree_sitter::{Language, Node, Parser};

const MAX_FILES: usize = 25_000;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 192 * 1024 * 1024;
const MAX_OCCURRENCES: usize = 15_000;
const MAX_INDEX_OCCURRENCES: usize = 1_000_000;

#[derive(Debug, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct IndexQuery {
    pub operation: String,
    pub query: String,
    pub path: Option<String>,
    pub line: Option<usize>,
    pub limit: Option<usize>,
    pub depth: Option<usize>,
    pub force: bool,
}

#[derive(Clone, Copy)]
enum SourceLanguage {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Tsx,
    Go,
}

impl SourceLanguage {
    fn for_file(path: &Path) -> Option<Self> {
        Some(
            match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
                "rs" => Self::Rust,
                "py" | "pyi" => Self::Python,
                "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
                "ts" | "mts" | "cts" => Self::TypeScript,
                "tsx" => Self::Tsx,
                "go" => Self::Go,
                _ => return None,
            },
        )
    }

    fn label(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::JavaScript => "javascript",
            Self::TypeScript => "typescript",
            Self::Tsx => "tsx",
            Self::Go => "go",
        }
    }

    fn grammar(self) -> Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct Location {
    path: String,
    line: usize,
    column: usize,
    end_line: usize,
    end_column: usize,
}

impl Location {
    fn from_node(path: &str, node: Node<'_>) -> Self {
        let start = node.start_position();
        let end = node.end_position();
        Self {
            path: path.into(),
            line: start.row + 1,
            column: start.column + 1,
            end_line: end.row + 1,
            end_column: end.column + 1,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct Symbol {
    name: String,
    qualified_name: String,
    kind: String,
    language: &'static str,
    location: Location,
}

#[derive(Debug, Clone, Serialize)]
struct Reference {
    name: String,
    enclosing_symbol: Option<String>,
    location: Location,
}

#[derive(Debug, Clone, Serialize)]
struct Call {
    caller: Option<String>,
    caller_name: Option<String>,
    callee: String,
    location: Location,
}

#[derive(Default)]
struct Document {
    bytes: u64,
    modified: Option<SystemTime>,
    fingerprint: u64,
    language: &'static str,
    syntax_errors: bool,
    truncated: bool,
    symbols: Vec<Symbol>,
    references: Vec<Reference>,
    calls: Vec<Call>,
}

impl Document {
    fn occurrence_count(&self) -> usize {
        self.symbols.len() + self.references.len() + self.calls.len()
    }

    fn names(&self) -> BTreeSet<&str> {
        self.symbols
            .iter()
            .map(|s| s.name.as_str())
            .chain(self.references.iter().map(|r| r.name.as_str()))
            .chain(
                self.calls.iter().flat_map(|c| {
                    std::iter::once(c.callee.as_str()).chain(c.caller_name.as_deref())
                }),
            )
            .collect()
    }
}

#[derive(Default)]
struct Index {
    files: BTreeMap<String, Document>,
    postings: BTreeMap<String, BTreeSet<String>>,
    occurrences: usize,
}

#[derive(Default, Serialize)]
struct Refresh {
    scanned: usize,
    parsed: usize,
    reused: usize,
    removed: usize,
    skipped: usize,
    access_errors: usize,
    limited: bool,
    elapsed_ms: u64,
}

impl Index {
    fn remove(&mut self, path: &str) -> bool {
        let Some(doc) = self.files.remove(path) else {
            return false;
        };
        self.occurrences -= doc.occurrence_count();
        for name in doc.names() {
            if let Some(paths) = self.postings.get_mut(name) {
                paths.remove(path);
                if paths.is_empty() {
                    self.postings.remove(name);
                }
            }
        }
        true
    }

    fn put(&mut self, path: String, doc: Document) {
        self.remove(&path);
        self.occurrences += doc.occurrence_count();
        for name in doc.names() {
            self.postings
                .entry(name.into())
                .or_default()
                .insert(path.clone());
        }
        self.files.insert(path, doc);
    }

    fn documents_for(&self, name: &str) -> impl Iterator<Item = &Document> {
        self.postings
            .get(name)
            .into_iter()
            .flatten()
            .filter_map(|path| self.files.get(path))
    }

    fn refresh(&mut self, policy: &SandboxPolicy, force: bool) -> Result<Refresh> {
        let started = Instant::now();
        let root = &policy.workspace_root;
        let paths = Arc::new(policy.workspace_search_policy()?);
        let directory_paths = paths.clone();
        let mut walker = WalkBuilder::new(root);
        walker
            .standard_filters(false)
            .git_ignore(true)
            .require_git(false)
            .follow_links(false)
            .sort_by_file_name(|a, b| a.cmp(b))
            .filter_entry(move |entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                if name.starts_with('.') || name.starts_with(".lizi-native-") {
                    return false;
                }
                if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                    return ![
                        "target",
                        "node_modules",
                        "dist",
                        "build",
                        "vendor",
                        "__pycache__",
                        "venv",
                        "coverage",
                    ]
                    .contains(&name.as_str())
                        && directory_paths.resolve_path(entry.path()).is_ok();
                }
                SourceLanguage::for_file(entry.path()).is_some()
            });
        let mut seen = BTreeSet::new();
        let mut stats = Refresh::default();
        let mut bytes = 0;
        let mut occurrences = 0;
        let mut parsers: HashMap<&'static str, Parser> = HashMap::new();
        for entry in walker.build() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    stats.access_errors += 1;
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let Some(language) = SourceLanguage::for_file(entry.path()) else {
                continue;
            };
            let relative = entry
                .path()
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/");
            stats.scanned += 1;
            if seen.len() >= MAX_FILES {
                stats.limited = true;
                break;
            }
            let Ok(path) = paths.resolve_path(entry.path()) else {
                stats.skipped += 1;
                continue;
            };
            let Ok(metadata) = fs::metadata(&path) else {
                stats.access_errors += 1;
                continue;
            };
            if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
                stats.skipped += 1;
                continue;
            }
            if bytes + metadata.len() > MAX_TOTAL_BYTES {
                stats.limited = true;
                break;
            }
            let modified = metadata.modified().ok();
            if let Some(existing) = self.files.get(&relative) {
                if !force
                    && modified.is_some()
                    && existing.modified == modified
                    && existing.bytes == metadata.len()
                {
                    if occurrences + existing.occurrence_count() > MAX_INDEX_OCCURRENCES {
                        stats.limited = true;
                        break;
                    }
                    occurrences += existing.occurrence_count();
                    bytes += existing.bytes;
                    seen.insert(relative);
                    stats.reused += 1;
                    continue;
                }
            }
            let Some(source) = read_source(&path) else {
                stats.skipped += 1;
                continue;
            };
            let actual_bytes = source.len() as u64;
            if bytes + actual_bytes > MAX_TOTAL_BYTES {
                stats.limited = true;
                break;
            }
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            source.hash(&mut hasher);
            let fingerprint = hasher.finish();
            if let Some(existing) = self
                .files
                .get_mut(&relative)
                .filter(|doc| doc.fingerprint == fingerprint && doc.bytes == actual_bytes)
            {
                if occurrences + existing.occurrence_count() > MAX_INDEX_OCCURRENCES {
                    stats.limited = true;
                    break;
                }
                existing.modified = modified;
                occurrences += existing.occurrence_count();
                bytes += existing.bytes;
                seen.insert(relative);
                stats.reused += 1;
                continue;
            }
            let parser = parsers.entry(language.label()).or_insert_with(Parser::new);
            parser
                .set_language(&language.grammar())
                .context("无法加载语言语法")?;
            let Some(tree) = parser.parse(&source, None) else {
                stats.skipped += 1;
                continue;
            };
            let mut doc = Document {
                bytes: actual_bytes,
                modified,
                fingerprint,
                language: language.label(),
                syntax_errors: tree.root_node().has_error(),
                ..Document::default()
            };
            collect(&relative, language, &source, tree.root_node(), &mut doc);
            if occurrences + doc.occurrence_count() > MAX_INDEX_OCCURRENCES {
                stats.limited = true;
                break;
            }
            occurrences += doc.occurrence_count();
            bytes += doc.bytes;
            stats.parsed += 1;
            seen.insert(relative.clone());
            self.put(relative, doc);
        }
        let removed: Vec<_> = self
            .files
            .keys()
            .filter(|path| !seen.contains(*path))
            .cloned()
            .collect();
        for path in removed {
            stats.removed += usize::from(self.remove(&path));
        }
        stats.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(stats)
    }

    fn coverage(&self, refresh: Refresh) -> Value {
        let mut languages = BTreeMap::new();
        for doc in self.files.values() {
            *languages.entry(doc.language).or_insert(0usize) += 1;
        }
        json!({"files":self.files.len(), "symbols":self.files.values().map(|d| d.symbols.len()).sum::<usize>(),
            "references":self.files.values().map(|d| d.references.len()).sum::<usize>(),
            "calls":self.files.values().map(|d| d.calls.len()).sum::<usize>(), "languages":languages,
            "syntax_error_files":self.files.values().filter(|d| d.syntax_errors).count(),
            "truncated_files":self.files.values().filter(|d| d.truncated).count(), "refresh":refresh})
    }
}

fn read_source(path: &Path) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .ok()?;
    if data.len() as u64 > MAX_FILE_BYTES
        || data.contains(&0)
        || std::str::from_utf8(&data).is_err()
    {
        return None;
    }
    Some(data)
}

fn identifier(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "identifier"
            | "type_identifier"
            | "field_identifier"
            | "property_identifier"
            | "private_property_identifier"
            | "namespace_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
    )
}

fn node_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    let name = node.utf8_text(source).ok()?;
    (!name.is_empty() && name.len() <= 256).then(|| name.to_owned())
}

fn last_identifier(node: Node<'_>) -> Option<Node<'_>> {
    if identifier(node) {
        return Some(node);
    }
    // Named fields prevent generic arguments and receiver types from being mistaken for the callee.
    for field in ["name", "field", "property", "attribute", "function"] {
        if let Some(child) = node.child_by_field_name(field) {
            return last_identifier(child);
        }
    }
    match node.kind() {
        "scoped_identifier"
        | "qualified_type"
        | "member_expression"
        | "selector_expression"
        | "attribute"
        | "generic_function" => {
            let mut cursor = node.walk();
            let children: Vec<_> = node.named_children(&mut cursor).collect();
            children
                .iter()
                .rev()
                .find_map(|child| last_identifier(*child))
        }
        _ => None,
    }
}

fn declaration_kind(node: Node<'_>) -> Option<&'static str> {
    Some(match node.kind() {
        "function_item"
        | "function_signature_item"
        | "function_definition"
        | "function_declaration"
        | "generator_function_declaration" => "function",
        "method_definition" | "method_declaration" | "method_signature" => "method",
        "struct_item" => "struct",
        "enum_item" | "enum_declaration" => "enum",
        "trait_item" | "interface_declaration" => "interface",
        "class_definition" | "class_declaration" | "abstract_class_declaration" => "class",
        "type_item" | "type_alias_declaration" | "type_spec" | "type_alias" => "type",
        "mod_item" | "module" | "internal_module" => "module",
        "const_item" | "const_spec" => "constant",
        "static_item" | "var_spec" => "variable",
        "macro_definition" => "macro",
        "variable_declarator" => match node.child_by_field_name("value").map(|n| n.kind()) {
            Some("arrow_function" | "function_expression" | "generator_function") => "function",
            Some("class") => "class",
            _ => "variable",
        },
        _ => return None,
    })
}

fn collect(
    path: &str,
    language: SourceLanguage,
    source: &[u8],
    root: Node<'_>,
    doc: &mut Document,
) {
    // Carry lexical enclosing declarations and identify declaration token ranges separately.
    let mut pending = vec![(root, Vec::<String>::new(), None::<(String, String)>)];
    let mut declaration_tokens = BTreeSet::new();
    while let Some((node, mut scope, mut caller)) = pending.pop() {
        if doc.occurrence_count() >= MAX_OCCURRENCES {
            doc.truncated = true;
            break;
        }
        if matches!(node.kind(), "comment" | "line_comment" | "block_comment") {
            continue;
        }
        if let Some(kind) = declaration_kind(node) {
            if let Some(name_node) = node.child_by_field_name("name").filter(|n| identifier(*n)) {
                if let Some(name) = node_name(name_node, source) {
                    declaration_tokens.insert(name_node.start_byte());
                    scope.push(name.clone());
                    let qualified_name = scope.join("::");
                    if matches!(kind, "function" | "method") {
                        caller = Some((qualified_name.clone(), name.clone()));
                    }
                    doc.symbols.push(Symbol {
                        name,
                        qualified_name,
                        kind: kind.into(),
                        language: language.label(),
                        location: Location::from_node(path, name_node),
                    });
                }
            }
        } else if node.kind() == "impl_item" {
            if let Some(name) = node
                .child_by_field_name("type")
                .and_then(last_identifier)
                .and_then(|n| node_name(n, source))
            {
                scope.push(name);
            }
        }
        if matches!(node.kind(), "call" | "call_expression" | "new_expression") {
            if let Some(callee_node) = node
                .child_by_field_name("function")
                .or_else(|| node.child_by_field_name("constructor"))
                .and_then(last_identifier)
            {
                if let Some(callee) = node_name(callee_node, source) {
                    doc.calls.push(Call {
                        caller: caller.as_ref().map(|c| c.0.clone()),
                        caller_name: caller.as_ref().map(|c| c.1.clone()),
                        callee,
                        location: Location::from_node(path, callee_node),
                    });
                }
            }
        }
        if identifier(node) && !declaration_tokens.contains(&node.start_byte()) {
            if let Some(name) = node_name(node, source) {
                doc.references.push(Reference {
                    name,
                    enclosing_symbol: (!scope.is_empty()).then(|| scope.join("::")),
                    location: Location::from_node(path, node),
                });
            }
        }
        let mut cursor = node.walk();
        let children: Vec<_> = node.named_children(&mut cursor).collect();
        for child in children.into_iter().rev() {
            pending.push((child, scope.clone(), caller.clone()));
        }
    }
}

type SharedIndex = Arc<Mutex<Index>>;
static CACHE: OnceLock<Mutex<VecDeque<(PathBuf, SharedIndex)>>> = OnceLock::new();

fn project_index(root: &Path) -> Result<SharedIndex> {
    let key = root.canonicalize()?;
    let mut cache = CACHE
        .get_or_init(|| Mutex::new(VecDeque::new()))
        .lock()
        .map_err(|_| anyhow!("索引缓存不可用"))?;
    if let Some(position) = cache.iter().position(|(path, _)| *path == key) {
        let entry = cache.remove(position).expect("known cache entry");
        let index = entry.1.clone();
        cache.push_front(entry);
        return Ok(index);
    }
    while cache.len() >= 2 {
        cache.pop_back();
    }
    let index = Arc::new(Mutex::new(Index::default()));
    cache.push_front((key, index.clone()));
    Ok(index)
}

/// Query results are syntax-derived candidates. Compiler/LSP name resolution is provided by the editor.
pub fn query(policy: &SandboxPolicy, request: &IndexQuery) -> Result<Value> {
    let operation = request.operation.as_str();
    if !matches!(
        operation,
        "index" | "search" | "definition" | "references" | "calls" | "impact"
    ) {
        bail!("未知工程查询类型");
    }
    let name = request.query.trim();
    if operation != "index" && (name.is_empty() || name.len() > 256) {
        bail!("请输入 1–256 字节的符号名");
    }
    let path = if let Some(path) = request.path.as_deref() {
        if Path::new(path).is_absolute() || path.is_empty() {
            bail!("请提供项目内相对路径");
        }
        let resolved = policy.resolve_workspace_search_path(Path::new(path))?;
        let root = policy.workspace_root.canonicalize()?;
        Some(
            resolved
                .strip_prefix(root)?
                .to_string_lossy()
                .replace('\\', "/"),
        )
    } else {
        None
    };
    let limit = request.limit.unwrap_or(50).clamp(1, 200);
    let shared = project_index(&policy.workspace_root)?;
    let mut index = shared.lock().map_err(|_| anyhow!("索引不可用"))?;
    let refreshed = index.refresh(policy, request.force || operation == "index")?;
    let coverage = index.coverage(refreshed);
    let data = match operation {
        "index" => json!({}),
        "search" => {
            let lower = name.to_lowercase();
            let mut found: Vec<_> = index
                .files
                .values()
                .flat_map(|d| &d.symbols)
                .filter(|s| s.qualified_name.to_lowercase().contains(&lower))
                .collect();
            let total = found.len();
            found.sort_by_key(|s| {
                (
                    s.name != name,
                    !s.name.to_lowercase().starts_with(&lower),
                    s.name.len(),
                    &s.location.path,
                    s.location.line,
                )
            });
            json!({"symbols":found.into_iter().take(limit).collect::<Vec<_>>(),"total":total})
        }
        "definition" => {
            let mut found: Vec<_> = index
                .documents_for(name)
                .flat_map(|d| &d.symbols)
                .filter(|s| s.name == name)
                .collect();
            let total = found.len();
            found.sort_by_key(|s| {
                (
                    path.as_deref().is_some_and(|p| p != s.location.path),
                    request
                        .line
                        .map(|line| line.abs_diff(s.location.line))
                        .unwrap_or(0),
                    &s.location.path,
                    s.location.line,
                )
            });
            json!({"definitions":found.into_iter().take(limit).collect::<Vec<_>>(),"total":total,"ambiguous":total>1})
        }
        "references" => {
            let found: Vec<_> = index
                .documents_for(name)
                .flat_map(|d| &d.references)
                .filter(|r| r.name == name)
                .collect();
            json!({"references":found.iter().take(limit).collect::<Vec<_>>(),"total":found.len()})
        }
        "calls" => {
            let incoming: Vec<_> = index
                .documents_for(name)
                .flat_map(|d| &d.calls)
                .filter(|c| c.callee == name)
                .collect();
            let outgoing: Vec<_> = index
                .documents_for(name)
                .flat_map(|d| &d.calls)
                .filter(|c| c.caller_name.as_deref() == Some(name))
                .collect();
            json!({"incoming":incoming.iter().take(limit).collect::<Vec<_>>(),"outgoing":outgoing.iter().take(limit).collect::<Vec<_>>(),"incoming_total":incoming.len(),"outgoing_total":outgoing.len()})
        }
        "impact" => impact(&index, name, limit, request.depth.unwrap_or(2).clamp(1, 5)),
        _ => unreachable!(),
    };
    Ok(
        json!({"operation":operation,"query":name,"coverage":coverage,"data":data,"resolution":"syntax_candidates", "note":"基于语法树识别声明、引用和调用候选。重名、动态分派、导入绑定及宏生成代码需要编辑器语言服务进一步验证。行列从 1 开始，列按 UTF-8 字节计算。"}),
    )
}

fn impact(index: &Index, name: &str, limit: usize, depth: usize) -> Value {
    let mut frontier = VecDeque::from([(name.to_owned(), 0usize)]);
    let mut visited = BTreeSet::from([name.to_owned()]);
    let mut affected_files = BTreeSet::new();
    let mut calls = Vec::new();
    let mut limited = false;
    while let Some((current, level)) = frontier.pop_front() {
        for doc in index.documents_for(&current) {
            for reference in doc.references.iter().filter(|r| r.name == current) {
                if affected_files.len() < limit {
                    affected_files.insert(reference.location.path.clone());
                } else if !affected_files.contains(&reference.location.path) {
                    limited = true;
                }
            }
            for symbol in doc.symbols.iter().filter(|s| s.name == current) {
                if affected_files.len() < limit {
                    affected_files.insert(symbol.location.path.clone());
                } else if !affected_files.contains(&symbol.location.path) {
                    limited = true;
                }
            }
            if level >= depth {
                continue;
            }
            for call in doc.calls.iter().filter(|c| c.callee == current) {
                if calls.len() >= limit {
                    limited = true;
                    break;
                }
                calls.push(json!({"depth":level+1,"call":call}));
                if let Some(caller) = &call.caller_name {
                    if visited.insert(caller.clone()) {
                        frontier.push_back((caller.clone(), level + 1));
                    }
                }
            }
        }
    }
    json!({"affected_files":affected_files,"call_paths":calls,"potential_symbols":visited,"depth":depth,"limited":limited})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(operation: &str, name: &str) -> IndexQuery {
        IndexQuery {
            operation: operation.into(),
            query: name.into(),
            ..Default::default()
        }
    }

    #[test]
    fn indexes_calls_references_and_only_reparses_changed_files() {
        let root = std::env::temp_dir().join(lizi_protocol::new_id("engineering"));
        fs::create_dir_all(root.join(".lizi")).unwrap();
        fs::write(
            root.join("core.rs"),
            "fn target() {}\nfn middle() { target(); }\n// fn target()\n",
        )
        .unwrap();
        fs::write(root.join("caller.py"), "def entry():\n    middle()\n").unwrap();
        fs::write(root.join(".lizi/hidden.rs"), "fn forbidden() {}\n").unwrap();
        fs::write(root.join(".gitignore"), "ignored.rs\n").unwrap();
        fs::write(root.join("ignored.rs"), "fn forbidden() {}\n").unwrap();
        let policy = SandboxPolicy::default_for_workspace(&root).unwrap();
        let initial = query(&policy, &req("index", "")).unwrap();
        assert_eq!(initial["coverage"]["refresh"]["parsed"], 2);
        let def = query(&policy, &req("definition", "target")).unwrap();
        assert_eq!(def["data"]["total"], 1);
        assert_eq!(def["coverage"]["refresh"]["reused"], 2);
        let references = query(&policy, &req("references", "target")).unwrap();
        assert_eq!(references["data"]["total"], 1);
        let impact = query(&policy, &req("impact", "target")).unwrap();
        assert_eq!(
            impact["data"]["affected_files"].as_array().unwrap().len(),
            2
        );
        assert_eq!(impact["data"]["call_paths"].as_array().unwrap().len(), 2);
        assert_eq!(
            query(&policy, &req("search", "forbidden")).unwrap()["data"]["total"],
            0
        );
        fs::write(root.join("core.rs"), "fn renamed() {}\n").unwrap();
        let second = query(&policy, &req("index", "")).unwrap();
        assert_eq!(second["coverage"]["refresh"]["parsed"], 1);
        assert_eq!(second["coverage"]["refresh"]["reused"], 1);
        fs::remove_file(root.join("caller.py")).unwrap();
        let third = query(&policy, &req("index", "")).unwrap();
        assert_eq!(third["coverage"]["refresh"]["removed"], 1);
        assert_eq!(
            query(&policy, &req("definition", "target")).unwrap()["data"]["total"],
            0
        );
        let mut blocked = req("definition", "renamed");
        blocked.path = Some(".lizi/hidden.rs".into());
        assert!(query(&policy, &blocked).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
