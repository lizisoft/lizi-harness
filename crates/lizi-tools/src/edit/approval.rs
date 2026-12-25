use super::*;

/// Render the exact candidate file without recording an observation, writing a
/// checkpoint, or modifying the target. The runtime binds an approved call to
/// `before_sha256` and `resolved_path` before letting it execute.
pub fn prepare_patch_preview(args: &Value, ctx: &ToolContext) -> Result<Value> {
    let label = args["path"].as_str().context("missing 'path'")?;
    let path = edit_path(ctx, label)?;
    ctx.versions.with_file(&path, |key| {
        let PreparedPatch {
            snapshot,
            new_bytes,
            ..
        } = prepare_patch(args, ctx, &path, key, label)?;
        let old_bytes = snapshot.as_ref().map(|file| file.bytes.as_slice());
        let before = TextFile::decode(old_bytes.unwrap_or_default())?;
        let after = TextFile::decode(&new_bytes)?;
        let old_label = if old_bytes.is_some() {
            format!("a/{label}")
        } else {
            "/dev/null".into()
        };
        let diff = TextDiff::from_lines(before.content, after.content)
            .unified_diff()
            .header(&old_label, &format!("b/{label}"))
            .to_string();
        Ok(json!({
            "path": label,
            "resolved_path": path.to_string_lossy(),
            "before": old_bytes.map(|_| before.content),
            "after": after.content,
            "before_bom": before.bom,
            "after_bom": after.bom,
            "before_bytes": old_bytes.map(<[u8]>::len),
            "after_bytes": new_bytes.len(),
            "before_sha256": old_bytes.map(file_digest),
            "after_sha256": file_digest(&new_bytes),
            "changed": old_bytes != Some(new_bytes.as_slice()),
            "diff": diff,
            "merge_source": args["merge_source"].as_str(),
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use lizi_protocol::ExecutionMode;
    use lizi_sandbox::{CheckpointManager, LocalGuardedSandbox, SandboxPolicy};
    use std::collections::HashSet;

    struct Fixture {
        root: PathBuf,
        ctx: ToolContext,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(new_id("lizi_patch_preview_test"));
            let store = EventStore::new(root.join("store")).unwrap();
            let sandbox = Arc::new(LocalGuardedSandbox::new(
                SandboxPolicy::default_for_workspace(&root).unwrap(),
            ));
            Self {
                ctx: ToolContext {
                    session_id: "test".into(),
                    execution_mode: ExecutionMode::Auto,
                    approved_calls: HashSet::new(),
                    store,
                    sandbox,
                    checkpoints: CheckpointManager::new(root.join("checkpoints")),
                    versions: FileVersionTracker::default(),
                    max_inline_bytes: 4096,
                    on_checkpoint: None,
                    exec_review: None,
                },
                root,
            }
        }

        fn preview(&self, args: &Value) -> Value {
            prepare_patch_preview(args, &self.ctx).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn preview_matches_guarded_write_for_multi_edit_and_mixed_line_endings() {
        let fixture = Fixture::new();
        let path = fixture.root.join("sample.txt");
        let original = "\u{feff}first=1\r\nmiddle=2\nlast=3\r\n";
        fs::write(&path, original).unwrap();
        let mut args = json!({
            "path": "sample.txt",
            "edits": [
                {"target": "last=3", "replacement": "last=4\nnew=5"},
                {"target": "first=1", "replacement": "first=9"}
            ]
        });
        let preview = fixture.preview(&args);
        assert_eq!(preview["before"], "first=1\r\nmiddle=2\nlast=3\r\n");
        assert_eq!(preview["after"], "first=9\r\nmiddle=2\nlast=4\r\nnew=5\r\n");
        assert_eq!(preview["before_bom"], true);
        assert_eq!(preview["after_bom"], true);
        assert_eq!(preview["before_sha256"], file_digest(original.as_bytes()));
        assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
        assert!(!fixture.root.join("checkpoints").exists());
        args["expected_sha256"] = preview["before_sha256"].clone();
        args["expected_resolved_path"] = preview["resolved_path"].clone();
        ApplyPatchTool.execute(args, &fixture.ctx).await.unwrap();
        let actual = fs::read(&path).unwrap();
        assert_eq!(preview["after_sha256"], file_digest(&actual));
        assert_eq!(preview["after"], TextFile::decode(&actual).unwrap().content);
    }

    #[tokio::test]
    async fn preview_new_empty_no_change_and_conflict() {
        let fixture = Fixture::new();
        let path = fixture.root.join("new.txt");
        let mut args = json!({"path": "new.txt", "full_content": ""});
        let new = fixture.preview(&args);
        assert!(new["before"].is_null());
        assert!(new["before_sha256"].is_null());
        assert_eq!(new["changed"], true);
        assert!(!path.exists());
        args["expected_sha256"] = new["before_sha256"].clone();
        fs::write(&path, "").unwrap();
        let rejected = ApplyPatchTool
            .execute(args.clone(), &fixture.ctx)
            .await
            .unwrap_err();
        assert!(rejected.to_string().contains("file version conflict"));
        let rejected = prepare_patch_preview(&args, &fixture.ctx).unwrap_err();
        assert!(rejected.to_string().contains("file version conflict"));
        args.as_object_mut().unwrap().remove("expected_sha256");
        let no_change = fixture.preview(&args);
        assert_eq!(no_change["before"], "");
        assert_eq!(no_change["changed"], false);
        args["expected_sha256"] = no_change["before_sha256"].clone();
        fs::write(&path, "\u{feff}").unwrap();
        let rejected = ApplyPatchTool
            .execute(args, &fixture.ctx)
            .await
            .unwrap_err();
        assert!(rejected.to_string().contains("file version conflict"));
        assert_eq!(fs::read(&path).unwrap(), UTF8_BOM);
        assert!(!fixture.root.join("checkpoints").exists());
    }

    #[tokio::test]
    async fn preview_reports_invalid_edits_and_preserves_exact_merge_bytes() {
        let fixture = Fixture::new();
        let path = fixture.root.join("sample.txt");
        let original = "same\r\nsame\r\nthird\r\n";
        fs::write(&path, original).unwrap();
        let invalid = json!({"path": "sample.txt", "target": "same", "replacement": "other"});
        assert!(prepare_patch_preview(&invalid, &fixture.ctx)
            .unwrap_err()
            .to_string()
            .contains("2 matches"));
        assert!(ApplyPatchTool
            .execute(invalid, &fixture.ctx)
            .await
            .unwrap_err()
            .to_string()
            .contains("2 matches"));
        assert!(!fixture.root.join("checkpoints").exists());
        let exact = "\u{feff}new\ncontent\r\nthird\n";
        let args = json!({
            "path": "sample.txt", "merge_source": "worker-1", "raw_content": exact,
            "expected_sha256": file_digest(original.as_bytes())
        });
        let preview = fixture.preview(&args);
        assert_eq!(preview["after"], "new\ncontent\r\nthird\n");
        assert_eq!(preview["after_bom"], true);
        assert_eq!(preview["merge_source"], "worker-1");
        ApplyPatchTool.execute(args, &fixture.ctx).await.unwrap();
        assert_eq!(fs::read(&path).unwrap(), exact.as_bytes());
    }
}
