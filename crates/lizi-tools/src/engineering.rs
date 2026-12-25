//! Bounded, incremental source-code index shared by the tools and local workbench.
mod index;

pub use index::{query, IndexQuery};

use crate::{Tool, ToolContext, ToolRegistry};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use lizi_protocol::ToolSpec;
use serde_json::{json, Value};
use std::sync::Arc;

const TOOLS: &[(&str, &str, &str)] = &[
    ("project_index", "index", "Refresh or inspect the syntax-tree source index for the current project. Lists coverage and skipped files."),
    ("symbol_search", "search", "Find project symbol declarations by exact or partial name, with source locations and kinds."),
    ("symbol_definition", "definition", "Find declaration candidates for a symbol name, optionally ranked for a source path and line."),
    ("symbol_references", "references", "Find syntax-tree identifier references to a symbol name. Results may include same-named symbols."),
    ("symbol_calls", "calls", "Find incoming and outgoing syntactic call candidates for a symbol name."),
    ("symbol_impact", "impact", "Find direct and transitive potential callers and affected files of a symbol (bounded by depth)."),
];

pub fn register(registry: &mut ToolRegistry) {
    for &(name, operation, description) in TOOLS {
        registry.register_builtin(Arc::new(EngineeringTool {
            name,
            operation,
            description,
        }));
    }
}

struct EngineeringTool {
    name: &'static str,
    operation: &'static str,
    description: &'static str,
}

#[async_trait]
impl Tool for EngineeringTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: self.description.into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Symbol name (required except project_index)"},
                    "path": {"type": "string", "description": "Optional workspace-relative source path to rank definition candidates"},
                    "line": {"type": "integer", "minimum": 1, "description": "1-based source line"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 200},
                    "depth": {"type": "integer", "minimum": 1, "maximum": 5, "description": "Impact analysis depth"},
                    "force": {"type": "boolean", "description": "Check file contents even when metadata is unchanged"}
                },
                "required": if self.operation == "index" { Vec::<String>::new() } else { vec!["query".to_owned()] }
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let mut args: IndexQuery = serde_json::from_value(args)?;
        args.operation = self.operation.into();
        let root = ctx.sandbox.policy().workspace_root.clone();
        let result = tokio::task::spawn_blocking(move || {
            let policy = lizi_sandbox::SandboxPolicy::default_for_workspace(&root)?;
            query(&policy, &args)
        })
        .await
        .map_err(|e| anyhow!("项目索引任务失败: {e}"))??;
        Ok(serde_json::to_string_pretty(&result)?)
    }
}
