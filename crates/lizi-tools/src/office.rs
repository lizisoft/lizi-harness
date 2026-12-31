//! Local, bounded Office processing. No shell, network, Office automation, or document actions.
mod excel;
mod package;
mod pdf;
mod slides;
mod word;
pub mod revision_doc;
pub mod revision_state;
pub mod revision_tools;

use crate::{edit::Snapshot, Tool, ToolContext, ToolRegistry};
use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use lizi_protocol::ToolSpec;
use lizi_sandbox::{file_digest, has_multiple_links, with_path_lock, SandboxPolicy};
use package::{Package, MAX_INPUT};
use serde_json::{json, Value};
use similar::TextDiff;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub fn register(registry: &mut ToolRegistry) {
    for name in [
        "office_read",
        "office_search",
        "office_create",
        "office_edit",
        "office_compose",
    ] {
        registry.register_builtin(Arc::new(OfficeTool(name)));
    }
}

fn extension(path: &Path) -> Result<String> {
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    ensure!(
        matches!(ext.as_str(), "docx" | "xlsx" | "pptx" | "pdf"),
        "unsupported document extension; use docx, xlsx, pptx or PDF"
    );
    Ok(ext)
}

fn check_location(policy: &SandboxPolicy, label: &str) -> Result<PathBuf> {
    ensure!(
        !label.is_empty()
            && !Path::new(label)
                .components()
                .any(|c| matches!(c, Component::ParentDir)),
        "invalid Office workspace path"
    );
    let resolved = policy.resolve_workspace_path(label)?;
    let candidate = policy.workspace_root.join(label);
    // Prevent editing through a link, including one resolving to another permitted project file.
    for path in candidate.ancestors() {
        let meta = match path.symlink_metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        #[cfg(windows)]
        let redirected = {
            use std::os::windows::fs::MetadataExt;
            meta.file_attributes() & 0x400 != 0
        };
        #[cfg(not(windows))]
        let redirected = meta.file_type().is_symlink();
        ensure!(
            !redirected,
            "Office paths cannot traverse symbolic links or reparse points"
        );
    }
    if resolved.exists() {
        ensure!(
            !has_multiple_links(&resolved)?,
            "Office paths cannot have multiple hard links"
        );
    }
    extension(&resolved)?;
    Ok(resolved)
}

fn snapshot(path: &Path) -> Result<Option<Snapshot>> {
    with_path_lock(path, || {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let before = file.metadata()?;
        ensure!(
            before.is_file() && before.len() <= MAX_INPUT as u64,
            "Office input is not a regular file or exceeds size limit"
        );
        let mut bytes = Vec::new();
        (&file).take(MAX_INPUT as u64 + 1).read_to_end(&mut bytes)?;
        let after = file.metadata()?;
        ensure!(
            bytes.len() as u64 == before.len()
                && before.len() == after.len()
                && before.modified().ok() == after.modified().ok(),
            "Office file changed while reading; retry the read"
        );
        Ok(Some(Snapshot {
            bytes,
            modified: after.modified().ok(),
        }))
    })
}

/// Structured extraction from bytes supplied by a trusted project boundary. Callers are
/// responsible for the path policy and reading at most 32 MiB from a regular local file.
pub fn extract_document(path: &Path, bytes: &[u8]) -> Result<Value> {
    ensure!(bytes.len() <= MAX_INPUT, "Office input exceeds size limit");
    let ext = extension(path)?;
    if ext == "pdf" {
        return pdf::read(bytes);
    }
    let package = Package::open(bytes)?;
    inspect(&ext, &package)
}

fn inspect(ext: &str, package: &Package) -> Result<Value> {
    let result = match ext {
        "docx" => word::read(package),
        "xlsx" => excel::read(package),
        "pptx" => slides::read(package),
        _ => bail!("unsupported Office format"),
    }?;
    ensure!(
        serde_json::to_vec(&result)?.len() <= 8 * 1024 * 1024,
        "document extraction exceeds structured output limit"
    );
    Ok(result)
}

fn create(ext: &str, content: &Value) -> Result<Package> {
    match ext {
        "docx" => word::create(content),
        "xlsx" => excel::create(content),
        "pptx" => slides::create(content),
        _ => bail!("PDF is available for text read only"),
    }
}

/// Project-local direct read used by the workbench and the model tool.
pub fn read_document(args: &Value, policy: &SandboxPolicy) -> Result<Value> {
    let label = args["path"].as_str().context("office_read requires path")?;
    let path = check_location(policy, label)?;
    let snap = snapshot(&path)?.context("document does not exist")?;
    let result = extract_document(&path, &snap.bytes)?;
    ensure!(
        check_location(policy, label)? == path,
        "document location changed during read"
    );
    Ok(json!({"path":label,"sha256":file_digest(&snap.bytes),"document":result}))
}

fn read_tracked(ctx: &ToolContext, label: &str) -> Result<Value> {
    let path = check_location(ctx.sandbox.policy(), label)?;
    ctx.versions.with_file(&path, |key| {
        let snap = snapshot(&path)?.context("document does not exist")?;
        let result = extract_document(&path, &snap.bytes)?;
        ensure!(
            check_location(ctx.sandbox.policy(), label)? == path,
            "document location changed during read"
        );
        let mut reply = json!({"path":label,"sha256":file_digest(&snap.bytes),"document":result});
        if let Err(error) = ctx.versions.record(
            key,
            &snap.bytes,
            snap.modified,
            &serde_json::to_string(&result)?,
            1,
        ) {
            reply["warning"] = json!(format!("Could not persist file observation: {error}"));
        }
        Ok(reply)
    })
}

/// Text records preserve locators for search and cross-document processing.
fn records(doc: &Value) -> Vec<(String, String)> {
    let mut values = Vec::new();
    match doc["format"].as_str() {
        Some("docx") => {
            if let Some(paragraphs) = doc["paragraphs"].as_array() {
                for p in paragraphs {
                    values.push((
                        format!("段落 {}", p["paragraph"]),
                        p["text"].as_str().unwrap_or_default().to_owned(),
                    ));
                }
            }
        }
        Some("xlsx") => {
            if let Some(sheets) = doc["sheets"].as_array() {
                for sheet in sheets {
                    if let Some(cells) = sheet["cells"].as_array() {
                        for cell in cells {
                            let loc = format!(
                                "{}!{}",
                                sheet["name"].as_str().unwrap_or_default(),
                                cell["cell"].as_str().unwrap_or_default()
                            );
                            let mut text = cell["value"]
                                .as_str()
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    if cell["value"].is_null() {
                                        String::new()
                                    } else {
                                        cell["value"].to_string()
                                    }
                                });
                            if let Some(formula) = cell["formula"]["text"].as_str() {
                                text.push_str(&format!(" [公式: ={formula}]"));
                            }
                            values.push((loc, text));
                        }
                    }
                }
            }
        }
        Some("pptx") => {
            if let Some(slides) = doc["slides"].as_array() {
                for slide in slides {
                    if let Some(paragraphs) = slide["paragraphs"].as_array() {
                        for p in paragraphs {
                            values.push((
                                format!("幻灯片 {} / 段落 {}", slide["slide"], p["paragraph"]),
                                p["text"].as_str().unwrap_or_default().to_owned(),
                            ));
                        }
                    }
                }
            }
        }
        Some("pdf") => {
            if let Some(pages) = doc["pages"].as_array() {
                for page in pages {
                    values.push((
                        format!("页 {}", page["page"]),
                        page["text"].as_str().unwrap_or_default().to_owned(),
                    ));
                }
            }
        }
        _ => {}
    }
    values
}

fn search(args: &Value, ctx: &ToolContext) -> Result<Value> {
    let labels = args["paths"]
        .as_array()
        .context("office_search requires paths")?;
    let query = args["query"]
        .as_str()
        .context("office_search requires query")?;
    ensure!(
        (1..=32).contains(&labels.len()) && !query.is_empty() && query.len() <= 4096,
        "invalid Office search request"
    );
    let mut results = Vec::new();
    let mut versions = Vec::new();
    for label in labels {
        let label = label.as_str().context("Office search path must be text")?;
        let read = read_tracked(ctx, label)?;
        versions.push(json!({"path":label,"sha256":read["sha256"]}));
        for (location, text) in records(&read["document"]) {
            if text.contains(query) {
                results.push(json!({"path":label,"location":location,"text":text}));
            }
            ensure!(
                results.len() <= 20000,
                "too many Office matches; narrow the search"
            );
        }
    }
    Ok(json!({"query":query,"matches":results,"versions":versions}))
}

struct Source {
    label: String,
    path: PathBuf,
    snapshot: Snapshot,
}
impl Source {
    fn version(&self) -> Value {
        json!({"path":self.label,"resolved_path":self.path.to_string_lossy(),"sha256":file_digest(&self.snapshot.bytes)})
    }
}

fn source(ctx: &ToolContext, label: &str, target: &Path) -> Result<Source> {
    let path = check_location(ctx.sandbox.policy(), label)?;
    let equal = if cfg!(windows) {
        path.to_string_lossy()
            .eq_ignore_ascii_case(&target.to_string_lossy())
    } else {
        path == target
    };
    ensure!(
        !equal,
        "Office writes require an output path different from the source document"
    );
    // The destination tracker lock may already be held. Never nest locks on two
    // document paths, otherwise simultaneous inverse copy operations could deadlock.
    let snap = snapshot(&path)?.context("source document does not exist")?;
    let key = if cfg!(windows) {
        path.to_string_lossy().to_lowercase()
    } else {
        path.to_string_lossy().into_owned()
    };
    ctx.versions.check(&key, label, Some(&snap))?;
    Ok(Source {
        label: label.into(),
        path,
        snapshot: snap,
    })
}

fn compose(ext: &str, title: &str, documents: &[(String, Value)]) -> Result<Value> {
    let mut blocks = vec![json!({"type":"title","text":title})];
    let mut sheets = Vec::new();
    let mut slides = Vec::new();
    for (i, (label, doc)) in documents.iter().enumerate() {
        let records = records(doc);
        ensure!(
            records.iter().any(|(_, text)| !text.trim().is_empty()),
            "no extractable text or cell values in {label}"
        );
        match ext {
            "docx" => {
                blocks.push(json!({"type":"heading1","text":label}));
                for (location, text) in records {
                    if !text.is_empty() {
                        blocks
                            .push(json!({"type":"paragraph","text":format!("{location}  {text}")}));
                    }
                }
            }
            "xlsx" => {
                let mut rows = vec![json!(["来源位置", "提取内容"])];
                rows.extend(records.iter().map(|(loc, text)| json!([loc, text])));
                sheets.push(json!({"name":format!("来源{}",i+1),"header":true,"rows":rows}));
            }
            "pptx" => {
                for (part, batch) in records.chunks(8).enumerate() {
                    let body: Vec<_> = batch
                        .iter()
                        .map(|(loc, text)| format!("{loc}  {text}"))
                        .collect();
                    slides.push(json!({"title":format!("{label} · {}",part+1),"body":body}));
                }
            }
            _ => bail!("PDF output is unsupported"),
        }
    }
    Ok(match ext {
        "docx" => json!({"blocks":blocks}),
        "xlsx" => json!({"sheets":sheets}),
        "pptx" => json!({"slides":slides}),
        _ => bail!("unsupported output"),
    })
}

struct Prepared {
    target: Option<Snapshot>,
    bytes: Vec<u8>,
    sources: Vec<Source>,
    preview: Value,
}

/// Shared candidate builder for approval and execution. It performs no writes or tracker updates.
fn prepare(
    name: &str,
    args: &Value,
    ctx: &ToolContext,
    path: &Path,
    key: &str,
    label: &str,
) -> Result<Prepared> {
    let ext = extension(path)?;
    ensure!(ext != "pdf", "PDF editing and creation are unsupported");
    if let Some(expected) = args.get("expected_resolved_path") {
        let expected = expected
            .as_str()
            .context("expected_resolved_path must be text")?;
        let expected = if cfg!(windows) {
            expected.to_lowercase()
        } else {
            expected.to_owned()
        };
        ensure!(
            expected == key,
            "Office output location changed since approval"
        );
    }
    let target = snapshot(path)?;
    let digest = target.as_ref().map(|file| file_digest(&file.bytes));
    if let Some(expected) = args.get("expected_sha256") {
        ensure!(
            *expected == json!(digest),
            "file version conflict for Office output; rerun preview"
        );
    }
    ctx.versions.check(key, label, target.as_ref())?;
    ensure!(
        target.is_none() || args["overwrite"].as_bool() == Some(true),
        "Office output already exists; select a new path or explicitly request overwrite"
    );
    let mut sources = Vec::new();
    let mut before = target
        .as_ref()
        .map(|snap| extract_document(path, &snap.bytes))
        .transpose()?;
    let package = match name {
        "office_create" => create(&ext, &args["content"])?,
        "office_edit" => {
            let input = args["source"]
                .as_str()
                .context("office_edit requires source")?;
            let source = source(ctx, input, path)?;
            ensure!(
                extension(&source.path)? == ext,
                "Office copy edit requires same output format"
            );
            let mut package = Package::open(&source.snapshot.bytes)?;
            package.validate_editable()?;
            if before.is_none() {
                before = Some(inspect(&ext, &package)?);
            }
            let edits = args["edits"]
                .as_array()
                .context("office_edit requires edits")?;
            ensure!(
                (1..=1000).contains(&edits.len()),
                "Office edits must contain 1-1000 operations"
            );
            match ext.as_str() {
                "docx" => word::edit(&mut package, edits)?,
                "xlsx" => excel::edit(&mut package, edits)?,
                "pptx" => slides::edit(&mut package, edits)?,
                _ => bail!("unsupported Office output"),
            };
            sources.push(source);
            package
        }
        "office_compose" => {
            let paths = args["sources"]
                .as_array()
                .context("office_compose requires sources")?;
            ensure!(
                (1..=32).contains(&paths.len()),
                "Office composition requires 1-32 source documents"
            );
            let mut docs = Vec::new();
            let mut total = 0usize;
            for input in paths {
                let label = input.as_str().context("source path must be text")?;
                let input = source(ctx, label, path)?;
                total += input.snapshot.bytes.len();
                ensure!(
                    total <= MAX_INPUT * 2,
                    "combined Office sources exceed memory limit"
                );
                let document = extract_document(&input.path, &input.snapshot.bytes)?;
                docs.push((label.to_owned(), document));
                sources.push(input);
            }
            create(
                &ext,
                &compose(&ext, args["title"].as_str().unwrap_or("文档汇总"), &docs)?,
            )?
        }
        _ => bail!("not an Office mutation"),
    };
    package.validate_editable()?;
    let after = inspect(&ext, &package)?;
    let bytes = package.finish()?;
    let source_versions: Vec<_> = sources.iter().map(Source::version).collect();
    let after_digest = file_digest(&bytes);
    if let Some(expected) = args.get("expected_source_versions") {
        ensure!(
            *expected == json!(source_versions),
            "Office source version or location changed since approval"
        );
    }
    if let Some(expected) = args.get("expected_after_sha256") {
        ensure!(
            *expected == json!(after_digest),
            "Office candidate changed since approval"
        );
    }
    let before_text = before
        .as_ref()
        .map(serde_json::to_string_pretty)
        .transpose()?;
    let after_text = serde_json::to_string_pretty(&after)?;
    ensure!(
        before_text.as_ref().map(String::len).unwrap_or(0) + after_text.len() <= 8 * 1024 * 1024,
        "complete Office approval summary exceeds size limit; narrow the operation"
    );
    let diff = TextDiff::from_lines(before_text.as_deref().unwrap_or_default(), &after_text)
        .unified_diff()
        .header("原有内容（编辑时为源文档）", "输出内容")
        .to_string();
    let changed = target.as_ref().map(|file| file.bytes.as_slice()) != Some(bytes.as_slice());
    let preview = json!({"path":label,"resolved_path":path.to_string_lossy(),"before":before_text,"after":after_text,"diff":diff,"before_sha256":digest,"after_sha256":after_digest,"before_bytes":target.as_ref().map(|file|file.bytes.len()),"after_bytes":bytes.len(),"changed":changed,"source_versions":source_versions,"operation":name});
    Ok(Prepared {
        target,
        bytes,
        sources,
        preview,
    })
}

pub fn prepare_office_preview(name: &str, args: &Value, ctx: &ToolContext) -> Result<Value> {
    let label = args["path"]
        .as_str()
        .context("Office output path required")?;
    let path = check_location(ctx.sandbox.policy(), label)?;
    ctx.versions.with_file(&path, |key| {
        Ok(prepare(name, args, ctx, &path, key, label)?.preview)
    })
}

fn write(name: &str, args: &Value, ctx: &ToolContext) -> Result<Value> {
    let label = args["path"]
        .as_str()
        .context("Office output path required")?;
    let path = check_location(ctx.sandbox.policy(), label)?;
    let (checkpoint,output)=ctx.versions.with_file(&path,|key|{
        let prepared=prepare(name,args,ctx,&path,key,label)?;
        for source in &prepared.sources {
            let current=check_location(ctx.sandbox.policy(),&source.label)?;
            ensure!(current==source.path&&snapshot(&current)?.as_ref().map(|snap|file_digest(&snap.bytes))==Some(file_digest(&source.snapshot.bytes)),"source document changed before Office write");
        }
        ensure!(check_location(ctx.sandbox.policy(),label)?==path,"Office output location changed before write");
        let checkpoint=ctx.checkpoints.write_checked(&path,prepared.target.as_ref().map(|snap|snap.bytes.as_slice()),&prepared.bytes,&format!("{name} {label}"))?;
        let mut output=json!({"path":label,"checkpoint":checkpoint,"sha256":prepared.preview["after_sha256"],"source_versions":prepared.preview["source_versions"],"bytes":prepared.bytes.len(),"changed":prepared.preview["changed"]});
        let modified=fs::metadata(&path).and_then(|meta|meta.modified()).ok();
        if let Err(error)=ctx.versions.record(key,&prepared.bytes,modified,prepared.preview["after"].as_str().unwrap_or_default(),1){output["warning"]=json!(format!("Could not persist file observation: {error}"));}
        Ok((checkpoint,output))
    })?;
    if let Some(callback) = &ctx.on_checkpoint {
        callback(checkpoint, label.to_owned(), format!("before {name}"));
    }
    Ok(output)
}

struct OfficeTool(&'static str);
#[async_trait]
impl Tool for OfficeTool {
    fn spec(&self) -> ToolSpec {
        let (desc,schema)=match self.0 {
            "office_read"=>("Read project DOCX paragraphs and tables, XLSX cells/formulas/charts, PPTX slides or PDF text; use returned locators for edits.",json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]})),
            "office_search"=>("Search literal text across specified local Office/PDF documents with file and element locators.",json!({"type":"object","properties":{"paths":{"type":"array","items":{"type":"string"}},"query":{"type":"string"}},"required":["paths","query"]})),
            "office_create"=>("Create a DOCX, XLSX or PPTX in the project after approval. DOCX content.blocks with type title/heading1/heading2/heading3/paragraph/caption/table and text or rows. XLSX content.sheets with name, rows (scalar or {value,style} / {formula,style}), optional header:true and chart {type:column/line,title,categories:A2:A5,values:B2:B5}. PPTX content.slides with title and body array of text.",json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"object"},"overwrite":{"type":"boolean"}},"required":["path","content"]})),
            "office_edit"=>("Copy-edit a DOCX/XLSX/PPTX; source is preserved and path is the output. DOCX edits {paragraph,target,replacement}, PPTX {slide,paragraph,target,replacement}, XLSX existing cell {sheet,cell,value or formula,optional style_index}. Text target must be unique.",json!({"type":"object","properties":{"source":{"type":"string"},"path":{"type":"string"},"edits":{"type":"array","items":{"type":"object"}},"overwrite":{"type":"boolean"}},"required":["source","path","edits"]})),
            _=>("Compose a new DOCX, XLSX or PPTX from project DOCX/XLSX/PPTX/PDF source text and cell values with source locators, preserving every source. Formulas are represented as text, not calculated.",json!({"type":"object","properties":{"sources":{"type":"array","items":{"type":"string"}},"path":{"type":"string"},"title":{"type":"string"},"overwrite":{"type":"boolean"}},"required":["sources","path"]})),
        };
        ToolSpec {
            name: self.0.into(),
            description: desc.into(),
            input_schema: schema,
        }
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let value = match self.0 {
            "office_read" => read_tracked(ctx, args["path"].as_str().context("path required")?)?,
            "office_search" => search(&args, ctx)?,
            _ => write(self.0, &args, ctx)?,
        };
        Ok(serde_json::to_string_pretty(&value)?)
    }
}
