//! Interrupt ConPTY startup in a separate test process, before any cursor reply.
use super::*;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use windows_sys::Win32::{
    Foundation::{FILETIME, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            GetProcessTimes, OpenProcess, TerminateProcess, WaitForSingleObject, DETACHED_PROCESS,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        },
    },
};

const HELPER: &str = "LIZI_TEST_INTERRUPTED_CONPTY";

#[test]
fn interrupted_host_fixture() {
    if std::env::var(HELPER).as_deref() != Ok("fixture") {
        return;
    }
    let (mut command, scope) = ProcessTree::prepare("Read-Host 'hold'").unwrap();
    command.cwd(std::env::current_dir().unwrap());
    let pair = portable_pty::native_pty_system().openpty(TERMINAL_SIZE).unwrap();
    let child = pair.slave.spawn_command(command).unwrap();
    let _tree = scope.bind(child.as_ref()).unwrap();
    // Keep both pipes open but deliberately do not process the startup query.
    thread::sleep(Duration::from_millis(250));
    std::fs::write("started", b"ready").unwrap();
    thread::sleep(Duration::from_secs(20));
    std::process::exit(1);
}

fn created(process: &impl AsRawHandle) -> u64 {
    let [mut start, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
    let ok = unsafe { GetProcessTimes(process.as_raw_handle(), &mut start, &mut end, &mut kernel, &mut user) };
    assert_ne!(ok, 0);
    (u64::from(start.dwHighDateTime) << 32) | u64::from(start.dwLowDateTime)
}

fn console_of(owner: &std::process::Child) -> OwnedHandle {
    // This disposable runner creates a single terminal. Take a real handle
    // while the owner is alive, never look up a PID after the owner exits.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        assert_ne!(snapshot, INVALID_HANDLE_VALUE);
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = std::mem::size_of_val(&entry) as u32;
        let mut found = Process32FirstW(snapshot.as_raw_handle(), &mut entry);
        while found != 0 {
            if entry.th32ParentProcessID == owner.id() {
                let end = entry.szExeFile.iter().position(|&x| x == 0).unwrap();
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if name.eq_ignore_ascii_case("conhost.exe") || name.eq_ignore_ascii_case("OpenConsole.exe") {
                    let access = PROCESS_SYNCHRONIZE | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION;
                    let handle = OpenProcess(access, 0, entry.th32ProcessID);
                    assert!(!handle.is_null(), "{}", io::Error::last_os_error());
                    let host = OwnedHandle::from_raw_handle(handle);
                    if created(&host) >= created(owner) {
                        return host;
                    }
                }
            }
            found = Process32NextW(snapshot.as_raw_handle(), &mut entry);
        }
    }
    panic!("fixture did not own a console host");
}

#[test]
fn conhost_exits_when_owner_dies_before_any_input() {
    let dir = std::env::temp_dir().join(lizi_protocol::new_id("lizi_interrupted_pty"));
    std::fs::create_dir(&dir).unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    crate::strip_sensitive_process_env(&mut command);
    // CREATE_NO_WINDOW would give the runner its own hidden console in
    // addition to the ConPTY. A detached fixture owns only the PTY host.
    command.creation_flags(DETACHED_PROCESS);
    let mut owner = command
        .args(["--exact", "pty_manager::terminal::conpty_tests::interrupted_host_fixture"])
        .current_dir(&dir)
        .env(HELPER, "fixture")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    while !dir.join("started").exists() {
        if owner.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            let _ = owner.kill();
            let _ = owner.wait();
            panic!("interrupted ConPTY fixture failed to start");
        }
        thread::sleep(POLL_INTERVAL);
    }
    let host = console_of(&owner);
    let handle = host.as_raw_handle();
    assert_eq!(unsafe { WaitForSingleObject(handle, 0) }, WAIT_TIMEOUT);
    owner.kill().unwrap();
    owner.wait().unwrap();
    let result = unsafe { WaitForSingleObject(handle, 3000) };
    if result == WAIT_TIMEOUT {
        // Even a regression must not leave our test console burning a CPU.
        unsafe {
            TerminateProcess(handle, 1);
            WaitForSingleObject(handle, 3000);
        }
    }
    std::fs::remove_file(dir.join("started")).unwrap();
    std::fs::remove_dir(dir).unwrap();
    assert_eq!(result, WAIT_OBJECT_0, "orphaned ConPTY host after abrupt exit");
}
