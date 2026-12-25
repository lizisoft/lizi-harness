use lizi_protocol::{new_id, ApprovalDecision, EventKind, ExecutionMode, SandboxMode, TurnStatus};
use lizi_store::{EventStore, HarnessConfig, McpServerConfig};
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

struct Workspace(PathBuf);

impl Workspace {
    fn new() -> Self {
        let path = std::env::temp_dir().join(new_id("lizi-cli-test"));
        fs::create_dir(&path).expect("create fixture workspace");
        Self(path)
    }

    fn store(&self) -> EventStore {
        EventStore::default_in_workspace(&self.0).expect("open fixture store")
    }

    fn lizi(&self, args: &[&str]) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_lizi"))
            .current_dir(&self.0)
            .args(args)
            .env_remove("LIZI_PROVIDER")
            .env_remove("LIZI_MODEL")
            .env_remove("LIZI_API_BASE")
            .env_remove("LIZI_API_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("launch CLI fixture");

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if child.try_wait().expect("poll CLI").is_some() {
                return child.wait_with_output().expect("read CLI output");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let output = child.wait_with_output().expect("read timed-out CLI output");
                panic!("CLI did not exit: {args:?}; {output:?}");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn fresh_ask_mode_denies_nonterminal_approval_without_hanging() {
    let workspace = Workspace::new();
    let output = workspace.lizi(&["run", "create hello.txt"]);
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    assert!(!workspace.0.join("hello.txt").exists());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Denied apply_patch"));

    let store = workspace.store();
    let sessions = store.list_sessions().unwrap();
    let events = store.load_events(&sessions[0].session_id).unwrap();
    let approval_id = events
        .iter()
        .find_map(|event| match &event.kind {
            EventKind::ToolApprovalRequested {
                request_id, call, ..
            } if call.name == "apply_patch" => Some(request_id),
            _ => None,
        })
        .expect("recorded approval request");
    assert!(events.iter().any(|event| matches!(
        &event.kind,
        EventKind::ToolApprovalResolved { request_id, decision: ApprovalDecision::Deny }
            if request_id == approval_id
    )));
}

#[test]
fn run_uses_saved_mode_and_explicit_overrides_and_rewind_records_event() {
    let workspace = Workspace::new();
    let store = workspace.store();
    let config = HarnessConfig {
        execution_mode: ExecutionMode::Auto,
        ..HarnessConfig::default()
    };
    store.save_config(&config).unwrap();

    let plan = workspace.lizi(&["run", "create hello.txt", "--mode", "plan"]);
    assert!(plan.status.success(), "{plan:?}");
    assert!(!workspace.0.join("hello.txt").exists());
    let ask = workspace.lizi(&["run", "create hello.txt", "--mode", "ask"]);
    assert_eq!(ask.status.code(), Some(5), "{ask:?}");
    assert!(!workspace.0.join("hello.txt").exists());

    fs::write(workspace.0.join("bug.txt"), "STATUS=BROKEN\n").unwrap();
    let run = workspace.lizi(&["run", "fix bug.txt"]);
    assert!(run.status.success(), "{run:?}");
    assert!(String::from_utf8_lossy(&run.stdout).contains("status=Unverified"));
    assert_eq!(
        fs::read_to_string(workspace.0.join("bug.txt")).unwrap(),
        "STATUS=FIXED\n"
    );
    let mut checkpoint = None;
    for session in store.list_sessions().unwrap() {
        for event in store.load_events(&session.session_id).unwrap() {
            if let EventKind::CheckpointCreated { checkpoint_id, .. } = event.kind {
                checkpoint = Some((session.session_id.clone(), checkpoint_id));
            }
        }
    }
    let (session_id, checkpoint_id) = checkpoint.expect("recorded checkpoint");
    let rewind = workspace.lizi(&["rewind", &session_id, &checkpoint_id]);
    assert!(rewind.status.success(), "{rewind:?}");
    assert_eq!(
        fs::read_to_string(workspace.0.join("bug.txt")).unwrap(),
        "STATUS=BROKEN\n"
    );
    assert!(store.load_events(&session_id).unwrap().iter().any(|event| {
        matches!(
            &event.kind,
            EventKind::CheckpointRewound { checkpoint_id: rewound, restored_files: 1 }
                if rewound == &checkpoint_id
        )
    }));
}

#[test]
fn verification_failure_and_budget_exhaustion_exit_nonzero() {
    let workspace = Workspace::new();
    let store = workspace.store();
    let config = HarnessConfig {
        sandbox_mode: SandboxMode::LocalGuarded,
        auto_verify_command: if cfg!(windows) {
            "echo fixture-verifier-failed & exit /b 9"
        } else {
            "echo fixture-verifier-failed; exit 9"
        }
        .into(),
        ..HarnessConfig::default()
    };
    store.save_config(&config).unwrap();
    fs::write(workspace.0.join("bug.txt"), "STATUS=BROKEN\n").unwrap();

    let output = workspace.lizi(&["run", "fix bug.txt", "--mode", "auto"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("status=VerificationFailed"));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("fixture-verifier-failed"),
        "the sandboxed fixture did not return its failure marker: {output:?}"
    );
    let session = &store.list_sessions().unwrap()[0].session_id;
    let events = store.load_events(session).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                &event.kind,
                EventKind::VerifierCompleted { passed: false, .. }
            ))
            .count(),
        // The offline Mock makes one edit and never changes the failed revision again.
        // verify-offline.py exercises the two-revision/two-failure path separately.
        1
    );
    assert!(events.iter().any(|event| matches!(
        &event.kind,
        EventKind::TurnCompleted {
            status: TurnStatus::VerificationFailed,
            ..
        }
    )));

    let budget = workspace.lizi(&["run", "fix bug.txt", "--max-steps", "1"]);
    assert_eq!(budget.status.code(), Some(4), "{budget:?}");
    assert!(String::from_utf8_lossy(&budget.stdout).contains("status=BudgetExhausted"));
}

#[test]
fn run_reports_configured_mcp_start_failure() {
    let workspace = Workspace::new();
    let config = HarnessConfig {
        mcp_servers: vec![McpServerConfig {
            name: "offline_fixture".into(),
            command: new_id("lizi-cli-missing-mcp-executable"),
            args: Vec::new(),
            env: Default::default(),
            enabled: true,
        }],
        ..HarnessConfig::default()
    };
    workspace.store().save_config(&config).unwrap();

    let run = workspace.lizi(&["run", "hello"]);
    assert!(run.status.success(), "{run:?}");
    assert!(String::from_utf8_lossy(&run.stdout).contains("MCP 'offline_fixture': failed"));
}
