use std::ffi::OsStr;
use std::process::Command;

/// Preserve ordinary host tooling variables while withholding inherited credentials.
/// Call before adding any explicit environment supplied by a trusted user.
/// On Windows the command also runs without opening a console window and at
/// below-normal priority so background tooling does not starve foreground apps.
/// Call before setting any custom creation flags, which must then include
/// CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS.
pub fn strip_sensitive_process_env(command: &mut Command) {
    command.env_clear().envs(host_environment());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW,
        };
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
}

pub(crate) fn strip_pty_env(command: &mut portable_pty::CommandBuilder) {
    // CommandBuilder adds Windows registry environment entries in addition to inherited
    // variables, so replace its complete environment with the filtered host snapshot.
    command.env_clear();
    for (name, value) in host_environment() {
        command.env(name, value);
    }
}

fn host_environment() -> impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os().filter(|(name, _)| !is_sensitive_name(name))
}

fn is_sensitive_name(name: &OsStr) -> bool {
    let name = name.to_string_lossy().to_ascii_uppercase();
    matches!(
        name.as_str(),
        "API_KEY"
            | "API_TOKEN"
            | "TOKEN"
            | "PASSWORD"
            | "SECRET"
            | "AUTHORIZATION"
            | "AWS_SECURITY_TOKEN"
            | "GOOGLE_APPLICATION_CREDENTIALS"
            | "AZURE_STORAGE_CONNECTION_STRING"
            | "AZURE_STORAGE_KEY"
            | "AWS_WEB_IDENTITY_TOKEN_FILE"
            | "GITHUB_PAT"
            | "CI_JOB_JWT"
            | "DATABASE_URL"
            | "HF_TOKEN"
            | "NPM_CONFIG__AUTH"
            | "NPM_CONFIG__AUTHTOKEN"
            | "SSH_AUTH_SOCK"
            | "SSH_ASKPASS"
            | "GIT_ASKPASS"
            | "GIT_CONFIG_COUNT"
            | "GIT_CONFIG_PARAMETERS"
            | "ENV"
            | "BASH_ENV"
    ) || [
        "_APIKEY",
        "_API_KEY",
        "_AUTH_CONFIG",
        "_TOKEN",
        "_PASSWORD",
        "_PASSWD",
        "_SECRET",
        "_SECRET_KEY",
        "_ACCESS_KEY",
        "_ACCESS_KEY_ID",
        "_PRIVATE_KEY",
        "_CREDENTIALS",
        "_SECRET_ACCESS_KEY",
    ]
    .iter()
    .any(|suffix| name.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        LocalGuardedSandbox, OsNativeSandbox, ProcessManager, SandboxBackend, SandboxPolicy,
    };
    use std::time::Duration;

    const FIXTURE: &str = "LIZI_PROCESS_ENV_FIXTURE";
    const CREDENTIALS: [&str; 7] = [
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "DEEPSEEK_API_KEY",
        "gEmInI_aPi_KeY",
        "OPENROUTER_API_KEY",
        "LIZI_API_KEY",
        "AWS_SECRET_ACCESS_KEY",
    ];

    #[test]
    fn sensitive_names_are_matched_case_insensitively() {
        for name in [
            "OPENAI_API_KEY",
            "lizi_api_key",
            "ANTHROPIC_API_KEY",
            "DEEPSEEK_API_KEY",
            "GEMINI_API_KEY",
            "OPENROUTER_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "CONTAINER_AUTH_CONFIG",
            "GITHUB_TOKEN",
        ] {
            assert!(is_sensitive_name(OsStr::new(name)), "{name}");
        }
        for name in ["PATH", "HOME", "TEMP", "LANG", "GIT_DIR", FIXTURE] {
            assert!(!is_sensitive_name(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn shells_and_background_processes_receive_only_filtered_environment() {
        // Inject fake credentials into an isolated test runner. Never mutate this test process's
        // environment or race other tests that may spawn processes in parallel.
        let mut command = Command::new(std::env::current_exe().unwrap());
        strip_sensitive_process_env(&mut command);
        let result = command
            .args(["--exact", "environment::tests::child_environment_fixture"])
            .env(FIXTURE, "kept")
            .envs(CREDENTIALS.map(|name| (name, "synthetic-credential")))
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "offline fixture failed: {}",
            String::from_utf8_lossy(&result.stdout)
        );
        assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    }

    #[tokio::test]
    async fn child_environment_fixture() {
        if std::env::var_os(FIXTURE).as_deref() != Some(OsStr::new("kept")) {
            return;
        }
        for name in CREDENTIALS {
            assert_eq!(
                std::env::var_os(name).as_deref(),
                Some(OsStr::new("synthetic-credential"))
            );
        }
        let command = if cfg!(windows) {
            let checks = CREDENTIALS
                .map(|name| format!("(Test-Path Env:{name})"))
                .join(" -or ");
            format!("if ({checks}) {{ exit 55 }}; Write-Output ('filtered=' + $env:{FIXTURE})")
        } else {
            let checks = CREDENTIALS.map(|name| format!("${{{name}+x}}")).join("");
            format!(
                "if [ -n \"{checks}\" ]; then exit 55; fi; printf 'filtered=%s\\n' \"${FIXTURE}\""
            )
        };
        let workspace = std::env::temp_dir().join(lizi_protocol::new_id("lizi_env_fixture"));
        std::fs::create_dir(&workspace).unwrap();
        let policy = SandboxPolicy::default_for_workspace(&workspace).unwrap();
        let local = LocalGuardedSandbox::new(policy.clone());
        let native = OsNativeSandbox::new(policy);
        for sandbox in [&local as &dyn SandboxBackend] {
            // Concurrent Windows tests can cold-start several PowerShell hosts.
            // Exercise the real environment without imposing a 10s startup SLA.
            let result = sandbox.exec(&command, Some(40)).await.unwrap();
            assert!(!result.timed_out, "filtered child did not start in time");
            assert_eq!(result.exit_code, 0);
            assert!(result.stdout.contains("filtered=kept"));
        }
        #[cfg(windows)]
        {
            // SET is a built-in cmd command and reports the child's actual
            // environment even on systems that prohibit external programs.
            let result = native.exec("set", Some(10)).await.unwrap();
            assert_eq!(result.exit_code, 0, "{result:?}");
            let names: Vec<_> = result
                .stdout
                .lines()
                .filter_map(|line| line.split_once('='))
                .map(|(name, _)| name.to_ascii_uppercase())
                .collect();
            assert!(names.iter().any(|name| name == "SYSTEMROOT"));
            for name in CREDENTIALS.into_iter().chain([FIXTURE]) {
                assert!(
                    !names.iter().any(|entry| entry.eq_ignore_ascii_case(name)),
                    "{name}"
                );
            }
        }
        #[cfg(not(windows))]
        let _ = native;
        let manager = ProcessManager::new();
        for use_pty in [false, true] {
            let process = if use_pty {
                manager
                    .start_pty_with_mode(
                        lizi_protocol::SandboxMode::TrustedLocal,
                        &command,
                        &workspace,
                    )
                    .await
                    .unwrap()
            } else {
                manager
                    .start_with_mode(
                        lizi_protocol::SandboxMode::TrustedLocal,
                        &command,
                        &workspace,
                    )
                    .await
                    .unwrap()
            };
            let snapshot = tokio::time::timeout(Duration::from_secs(40), async {
                loop {
                    let snapshot = manager.logs(&process.id, 100).await.unwrap();
                    if !snapshot.running
                        && snapshot
                            .lines
                            .iter()
                            .any(|line| line.contains("filtered=kept"))
                    {
                        return snapshot;
                    }
                    if !snapshot.running && snapshot.exit_code.is_some_and(|code| code != 0) {
                        panic!("child did not receive the expected filtered environment");
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("background command must report the filtered environment");
            assert_eq!(snapshot.exit_code, Some(0));
        }
        std::fs::remove_dir(workspace).unwrap();
    }
}
