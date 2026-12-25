//! Windows kernel isolation. A fresh zero-capability LPAC profile and a Job
//! Object are established before the primary thread is allowed to execute.
use crate::os_sandbox::WindowsJobGuard;
use crate::workspace_copy::WorkspaceCopy;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::ffi::{c_void, OsStr, OsString};
use std::fs::File;
use std::io;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use windows_sys::Win32::{
    Foundation::{
        LocalFree, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        },
        EqualSid, FreeSid, GetTokenInformation,
        Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile},
        TokenAppContainerSid, TokenCapabilities, TokenGroups, TokenIsAppContainer, TokenUser, PSID,
        SECURITY_ATTRIBUTES, SECURITY_CAPABILITIES, TOKEN_APPCONTAINER_INFORMATION, TOKEN_GROUPS,
        TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::CreateDirectoryW,
    System::{
        Console::{ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON},
        Pipes::CreatePipe,
        SystemInformation::GetSystemDirectoryW,
        Threading::*,
        WindowsProgramming::PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT,
    },
};

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn dos_path(path: &Path) -> OsString {
    let path = path.as_os_str().to_string_lossy();
    if let Some(path) = path.strip_prefix(r"\\?\UNC\") {
        return OsString::from(format!(r"\\{path}"));
    }
    OsString::from(path.strip_prefix(r"\\?\").unwrap_or(&path))
}

fn last_error() -> io::Error {
    io::Error::last_os_error()
}

fn check(ok: i32, description: &str) -> Result<()> {
    if ok == 0 {
        return Err(last_error()).context(description.to_string());
    }
    Ok(())
}

fn system_directory() -> Result<PathBuf> {
    let mut path = vec![0; 32768];
    let n = unsafe { GetSystemDirectoryW(path.as_mut_ptr(), path.len() as u32) } as usize;
    if n == 0 || n >= path.len() {
        return Err(last_error()).context("cannot locate Windows system directory");
    }
    use std::os::windows::ffi::OsStringExt;
    Ok(PathBuf::from(OsString::from_wide(&path[..n])))
}

fn sid_string(sid: PSID) -> Result<String> {
    let mut result = null_mut();
    check(
        unsafe { ConvertSidToStringSidW(sid, &mut result) },
        "could not encode Windows SID",
    )?;
    let mut len = 0;
    unsafe {
        while *result.add(len) != 0 {
            len += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(result, len));
        LocalFree(result.cast());
        Ok(text)
    }
}

fn token_for_process(process: HANDLE) -> Result<OwnedHandle> {
    let mut token = null_mut();
    check(
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) },
        "could not inspect Windows process token",
    )?;
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

fn token_info(token: &OwnedHandle, kind: i32) -> Result<Vec<usize>> {
    let mut bytes = 0;
    unsafe { GetTokenInformation(token.as_raw_handle(), kind, null_mut(), 0, &mut bytes) };
    if bytes == 0 {
        return Err(last_error()).context("could not size Windows token information");
    }
    let mut buf = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
    check(
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                kind,
                buf.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            )
        },
        "could not inspect Windows token information",
    )?;
    Ok(buf)
}

struct AppContainer {
    name: Vec<u16>,
    sid: PSID,
    deleted: bool,
}

// The profile owns an allocated immutable SID until its process tree is gone.
unsafe impl Send for AppContainer {}

impl AppContainer {
    fn new() -> Result<Self> {
        let name = wide(lizi_protocol::new_id("LiziIsolation"));
        let title = wide("Lizi isolated command");
        let mut sid = null_mut();
        let status = unsafe {
            CreateAppContainerProfile(
                name.as_ptr(),
                title.as_ptr(),
                title.as_ptr(),
                null(),
                0,
                &mut sid,
            )
        };
        if status < 0 || sid.is_null() {
            bail!("strict AppContainer creation failed (HRESULT {status:#010x}); no command was launched");
        }
        Ok(Self {
            name,
            sid,
            deleted: false,
        })
    }

    fn create_root(&self, path: &Path) -> Result<()> {
        create_private_directory(path, Some(self.sid))
    }

    fn verify_process(&self, process: HANDLE) -> Result<()> {
        let token = token_for_process(process)?;
        let is_container = token_info(&token, TokenIsAppContainer)?;
        let sid = token_info(&token, TokenAppContainerSid)?;
        let capabilities = token_info(&token, TokenCapabilities)?;
        let groups = token_info(&token, TokenGroups)?;
        let package =
            unsafe { (*sid.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer };
        if unsafe { *is_container.as_ptr().cast::<u32>() } != 1
            || package.is_null()
            || unsafe { EqualSid(package, self.sid) } == 0
            || unsafe { *capabilities.as_ptr().cast::<u32>() } != 0
        {
            bail!("Windows failed to establish the requested zero-capability AppContainer token");
        }
        let groups = unsafe { &*groups.as_ptr().cast::<TOKEN_GROUPS>() };
        let groups = unsafe {
            std::slice::from_raw_parts(groups.Groups.as_ptr(), groups.GroupCount as usize)
        };
        for group in groups {
            const SE_GROUP_ENABLED: u32 = 0x00000004;
            if group.Attributes & SE_GROUP_ENABLED != 0 && sid_string(group.Sid)? == "S-1-15-2-1" {
                bail!("Windows AppContainer did not opt out of All Application Packages");
            }
        }
        Ok(())
    }

    fn cleanup(&mut self) -> Result<()> {
        if !self.deleted {
            let status = unsafe { DeleteAppContainerProfile(self.name.as_ptr()) };
            if status < 0 {
                bail!("could not delete temporary AppContainer profile (HRESULT {status:#010x})");
            }
            self.deleted = true;
        }
        Ok(())
    }
}

pub(crate) fn create_host_private_directory(path: &Path) -> Result<()> {
    create_private_directory(path, None)
}

fn create_private_directory(path: &Path, container_sid: Option<PSID>) -> Result<()> {
    let token = token_for_process(unsafe { GetCurrentProcess() })?;
    let user = token_info(&token, TokenUser)?;
    let user_sid = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut sddl = format!(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{})",
        sid_string(user_sid)?
    );
    if let Some(sid) = container_sid {
        sddl.push_str(&format!(
            "(A;OICI;FA;;;{})S:(ML;OICI;NW;;;LW)",
            sid_string(sid)?
        ));
    }
    let sddl = wide(sddl);
    let mut descriptor = null_mut();
    check(
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        },
        "cannot construct private per-process directory ACL",
    )?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let ok = unsafe { CreateDirectoryW(wide(path).as_ptr(), &attributes) };
    let result = check(ok, "cannot create private per-process directory");
    unsafe { LocalFree(descriptor) };
    result
}

impl Drop for AppContainer {
    fn drop(&mut self) {
        if let Err(error) = self.cleanup() {
            eprintln!("isolated AppContainer cleanup: {error:#}");
        }
        unsafe {
            FreeSid(self.sid);
        }
    }
}

struct Attributes {
    _memory: Vec<usize>,
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl Attributes {
    fn new(count: u32) -> Result<Self> {
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes) };
        let mut memory = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = memory.as_mut_ptr().cast();
        check(
            unsafe { InitializeProcThreadAttributeList(list, count, 0, &mut bytes) },
            "could not initialize Windows process isolation attributes",
        )?;
        Ok(Self {
            _memory: memory,
            list,
        })
    }

    fn set<T>(&self, attribute: u32, data: &T) -> Result<()> {
        check(
            unsafe {
                UpdateProcThreadAttribute(
                    self.list,
                    0,
                    attribute as usize,
                    (data as *const T).cast(),
                    size_of::<T>(),
                    null_mut(),
                    null(),
                )
            },
            "could not configure Windows process isolation attribute",
        )
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.list) }
    }
}

pub(crate) struct Launch {
    job: WindowsJobGuard,
    copy: WorkspaceCopy,
    profile: AppContainer,
}

impl Launch {
    pub(crate) fn new(workspace: &Path) -> Result<Self> {
        let profile = AppContainer::new()?;
        let copy = WorkspaceCopy::new(workspace, |path| profile.create_root(path))?;
        let job = WindowsJobGuard::create(64)?;
        Ok(Self { job, copy, profile })
    }

    fn environment(&self, extra: &HashMap<String, String>) -> Result<Vec<u16>> {
        let system = system_directory()?;
        let windows = system
            .parent()
            .context("Windows system directory has no parent")?;
        let home = dos_path(self.copy.scratch());
        let scratch = self.copy.scratch();
        let mut vars = BTreeMap::<String, OsString>::new();
        let mut put = |name: &str, value: OsString| {
            vars.insert(name.to_ascii_uppercase(), value);
        };
        put("SYSTEMROOT", windows.as_os_str().to_owned());
        put("WINDIR", windows.as_os_str().to_owned());
        put("COMSPEC", system.join("cmd.exe").into_os_string());
        put(
            "PATH",
            std::env::join_paths([
                system.clone(),
                system.join("WindowsPowerShell").join("v1.0"),
            ])?,
        );
        put("PATHEXT", ".COM;.EXE;.BAT;.CMD".into());
        put("USERPROFILE", home.clone());
        put("HOME", home);
        put("APPDATA", dos_path(&scratch.join("roaming")));
        put("LOCALAPPDATA", dos_path(&scratch.join("local")));
        put("TEMP", dos_path(&scratch.join("temp")));
        put("TMP", dos_path(&scratch.join("temp")));
        if let Some(drive) = windows.components().next() {
            put("SYSTEMDRIVE", drive.as_os_str().to_owned());
        }
        for (name, value) in extra {
            if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
                bail!("invalid explicit child environment variable");
            }
            put(name, value.into());
        }
        let mut block = Vec::new();
        for (name, value) in vars {
            block.extend(name.encode_utf16());
            block.push('=' as u16);
            block.extend(value.encode_wide());
            block.push(0);
        }
        block.push(0);
        Ok(block)
    }

    /// Resolve a program only in the staged project or the Windows system
    /// directory. Mapping an arbitrary host executable into an LPAC process
    /// would otherwise expose the bytes of the mapped image to that process.
    fn resolve_program(&self, name: &str) -> Result<PathBuf> {
        let path = Path::new(name);
        let system = system_directory()?.canonicalize()?;
        let candidates = if path.is_absolute() {
            let path = path.canonicalize()?;
            if let Ok(relative) = path.strip_prefix(self.copy.original()) {
                vec![self.copy.project().join(relative)]
            } else {
                vec![path]
            }
        } else if path.components().count() > 1 {
            vec![self.copy.project().join(path)]
        } else {
            let dirs = [self.copy.project().to_path_buf(), system.clone()];
            dirs.into_iter()
                .flat_map(|dir| [dir.join(path), dir.join(format!("{name}.exe"))])
                .collect()
        };
        let project = self.copy.project().canonicalize()?;
        candidates.into_iter().filter_map(|path| path.canonicalize().ok())
            .find(|path| path.is_file() && (path.starts_with(&project) || path.starts_with(&system)))
            .with_context(|| format!("executable '{name}' is unavailable inside the isolated project or Windows system directory"))
    }

    pub(crate) fn shell(self, command: &str, interactive: bool) -> Result<PipeChild> {
        let (program, args) = self.shell_invocation(command, interactive)?;
        self.piped(&program, &args, &HashMap::new())
    }

    pub(crate) fn piped(
        self,
        program: &Path,
        args: &[String],
        extra: &HashMap<String, String>,
    ) -> Result<PipeChild> {
        let (stdin_read, stdin_write) = pipe()?;
        let (stdout_read, stdout_write) = pipe()?;
        let (stderr_read, stderr_write) = pipe()?;
        let handles = [
            stdin_read.as_raw_handle(),
            stdout_write.as_raw_handle(),
            stderr_write.as_raw_handle(),
        ];
        for handle in handles {
            check(
                unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) },
                "could not configure child pipe",
            )?;
        }
        let child = self.spawn(program, args, extra, Some(handles), None)?;
        drop((stdin_read, stdout_write, stderr_write));
        Ok(PipeChild {
            child,
            stdin: stdin_write,
            stdout: stdout_read,
            stderr: stderr_read,
        })
    }

    pub(crate) fn direct(
        self,
        program: &str,
        args: &[String],
        extra: &HashMap<String, String>,
    ) -> Result<PipeChild> {
        let resolved = self.resolve_program(program)?;
        self.piped(&resolved, args, extra)
    }

    pub(crate) fn terminal(self, command: &str, terminal: HPCON) -> Result<NativeChild> {
        let (program, args) = self.shell_invocation(command, true)?;
        self.spawn(&program, &args, &HashMap::new(), None, Some(terminal))
    }

    fn shell_invocation(&self, command: &str, interactive: bool) -> Result<(PathBuf, Vec<String>)> {
        // Windows PowerShell 5.1 requires host registry permissions at
        // startup and PowerShell 7 requires privileges to register its ETW
        // provider. Never weaken isolation or disable auditing to start them.
        // cmd.exe is a working Windows system shell inside a zero-capability
        // LPAC, and its actual syntax is advertised by sandbox_shell_name.
        let _ = interactive;
        // Windows 10 AppContainer processes may be unable to create another
        // desktop process. Launch ordinary executable/argument invocations
        // directly under the exact same LPAC + Job Object instead.
        if let Some((program, args)) = simple_invocation(command) {
            if let Ok(resolved) = self.resolve_program(&program) {
                if resolved.extension().is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("com")
                }) {
                    return Ok((resolved, args));
                }
            }
        }
        Ok((
            system_directory()?.join("cmd.exe"),
            vec!["/D".into(), "/S".into(), "/C".into(), command.into()],
        ))
    }

    fn spawn(
        self,
        program: &Path,
        args: &[String],
        extra: &HashMap<String, String>,
        handles: Option<[HANDLE; 3]>,
        terminal: Option<HPCON>,
    ) -> Result<NativeChild> {
        let capabilities = SECURITY_CAPABILITIES {
            AppContainerSid: self.profile.sid,
            Capabilities: null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        };
        let policy = PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
        let attributes = Attributes::new(3)?;
        attributes.set(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, &capabilities)?;
        attributes.set(
            PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
            &policy,
        )?;
        let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.lpAttributeList = attributes.list;
        let mut flags =
            CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT;
        if let Some(handles) = handles.as_ref() {
            attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles)?;
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = handles[0];
            startup.StartupInfo.hStdOutput = handles[1];
            startup.StartupInfo.hStdError = handles[2];
            flags |= CREATE_NO_WINDOW;
        }
        if let Some(terminal) = terminal {
            // As with the standard ConPTY backend, explicitly invalidate the
            // initial stdio handles to prevent inheriting host redirections.
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
            startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
            startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
            // The pseudoconsole attribute's value is the HPCON itself (not a
            // pointer to a variable holding it), unlike the other attributes.
            check(
                unsafe {
                    UpdateProcThreadAttribute(
                        attributes.list,
                        0,
                        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                        terminal as *const c_void,
                        size_of::<HPCON>(),
                        null_mut(),
                        null(),
                    )
                },
                "could not attach isolated process to ConPTY",
            )?;
        }
        let environment = self.environment(extra)?;
        let exe = dos_path(program);
        let mut line = quote(&exe);
        if program
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe"))
            && args.len() == 4
            && args[0..3] == ["/D", "/S", "/C"]
        {
            // cmd.exe has different command-line quoting from CRT programs.
            line.extend(r#" /D /S /C ""#.encode_utf16());
            line.extend(args[3].encode_utf16());
            line.push('"' as u16);
        } else {
            for arg in args {
                line.push(' ' as u16);
                line.extend(quote(OsStr::new(arg)));
            }
        }
        line.push(0);
        let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
        let ok = unsafe {
            CreateProcessW(
                wide(&exe).as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                i32::from(handles.is_some()),
                flags,
                environment.as_ptr().cast(),
                wide(dos_path(self.copy.project())).as_ptr(),
                &startup.StartupInfo,
                &mut info,
            )
        };
        check(
            ok,
            "strict LPAC process creation failed; no unsandboxed command was launched",
        )?;
        let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
        let thread = unsafe { OwnedHandle::from_raw_handle(info.hThread) };
        let ready = self
            .profile
            .verify_process(process.as_raw_handle())
            .and_then(|_| self.job.assign_raw_handle(process.as_raw_handle()))
            .and_then(|_| {
                if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                    Err(last_error()).context("could not resume isolated Windows process")
                } else {
                    Ok(())
                }
            });
        if let Err(error) = ready {
            unsafe {
                TerminateProcess(process.as_raw_handle(), 1);
                WaitForSingleObject(process.as_raw_handle(), 5000);
            }
            return Err(error);
        }
        Ok(NativeChild {
            process: Some(process),
            launch: Some(self),
        })
    }
}

/// Windows standard argv quoting, including embedded quotes and trailing slashes.
fn quote(value: &OsStr) -> Vec<u16> {
    let mut output = vec!['"' as u16];
    let mut slashes = 0;
    for unit in value.encode_wide() {
        if unit == '\\' as u16 {
            slashes += 1;
            continue;
        }
        if unit == '"' as u16 {
            output.extend(std::iter::repeat_n('\\' as u16, slashes * 2 + 1));
        } else {
            output.extend(std::iter::repeat_n('\\' as u16, slashes));
        }
        slashes = 0;
        output.push(unit);
    }
    output.extend(std::iter::repeat_n('\\' as u16, slashes * 2));
    output.push('"' as u16);
    output
}

pub(crate) fn shell_name() -> &'static str {
    "cmd.exe"
}

pub(crate) fn decode_output(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.into();
    }
    if bytes.starts_with(&[0xff, 0xfe]) {
        let chars: Vec<_> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&chars);
    }
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_OEMCP};
    let Ok(length) = i32::try_from(bytes.len()) else {
        return String::from_utf8_lossy(bytes).into_owned();
    };
    let needed = unsafe { MultiByteToWideChar(CP_OEMCP, 0, bytes.as_ptr(), length, null_mut(), 0) };
    if needed > 0 {
        let mut output = vec![0u16; needed as usize];
        let converted = unsafe {
            MultiByteToWideChar(
                CP_OEMCP,
                0,
                bytes.as_ptr(),
                length,
                output.as_mut_ptr(),
                needed,
            )
        };
        if converted > 0 {
            return String::from_utf16_lossy(&output[..converted as usize]);
        }
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn simple_invocation(command: &str) -> Option<(String, Vec<String>)> {
    // Only the uncomplicated argv subset is eligible. Shell expansion,
    // redirection, control operators and escape syntax stay with cmd.exe.
    if command.contains(['&', '|', '<', '>', '^', '%', '!', '\r', '\n', '(', ')']) {
        return None;
    }
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut started = false;
    for c in command.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if started {
        words.push(word);
    }
    if words.is_empty() {
        return None;
    }
    let program = words.remove(0);
    if matches!(
        program.to_ascii_lowercase().as_str(),
        "echo"
            | "dir"
            | "set"
            | "cd"
            | "type"
            | "copy"
            | "move"
            | "del"
            | "erase"
            | "mkdir"
            | "md"
            | "rmdir"
            | "rd"
            | "ren"
            | "rename"
            | "call"
            | "exit"
            | "ver"
            | "cls"
            | "if"
            | "for"
            | "start"
            | "setlocal"
            | "endlocal"
            | "goto"
            | "pushd"
            | "popd"
            | "pause"
            | "rem"
            | "color"
            | "title"
    ) {
        return None;
    }
    Some((program, words))
}

fn pipe() -> Result<(File, File)> {
    let mut read = null_mut();
    let mut write = null_mut();
    check(
        unsafe { CreatePipe(&mut read, &mut write, null(), 0) },
        "could not create Windows process pipe",
    )?;
    Ok(unsafe { (File::from_raw_handle(read), File::from_raw_handle(write)) })
}

pub(crate) struct PipeChild {
    pub child: NativeChild,
    pub stdin: File,
    pub stdout: File,
    pub stderr: File,
}

pub(crate) struct NativeChild {
    process: Option<OwnedHandle>,
    launch: Option<Launch>,
}

impl NativeChild {
    pub(crate) fn try_wait(&self) -> Result<Option<i32>> {
        let process = self
            .process
            .as_ref()
            .context("isolated process already finalized")?;
        match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                check(
                    unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) },
                    "cannot read command exit status",
                )?;
                Ok(Some(code as i32))
            }
            _ => Err(last_error()).context("could not wait for isolated command"),
        }
    }

    pub(crate) fn finish(&mut self, publish: bool) -> Result<()> {
        self.finish_with(
            publish,
            &crate::review::CommandPublication::Legacy,
            &std::sync::atomic::AtomicBool::new(false),
        )
    }

    fn stop_tree(&mut self) -> Result<()> {
        if let Some(scope) = self.launch.as_ref() {
            if self.process.is_some() {
                scope.job.terminate_and_wait()?;
                drop(self.process.take());
            }
        }
        Ok(())
    }

    fn finish_with(
        &mut self,
        publish: bool,
        mode: &crate::review::CommandPublication,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<()> {
        self.stop_tree()?;
        if let Some(mut scope) = self.launch.take() {
            let publication = if publish {
                match mode {
                    crate::review::CommandPublication::Legacy => scope.copy.publish(),
                    crate::review::CommandPublication::Reviewed(review) => {
                        scope.copy.publish_reviewed(review, cancelled)
                    }
                    crate::review::CommandPublication::Discard => Ok(()),
                }
            } else {
                Ok(())
            };
            let workspace = scope.copy.cleanup();
            let profile = scope.profile.cleanup();
            if let Err(error) = publication {
                if let Err(cleanup) = workspace.and(profile) {
                    return Err(error)
                        .context(format!("isolated cleanup also failed: {cleanup:#}"));
                }
                return Err(error);
            }
            workspace?;
            profile?;
        }
        Ok(())
    }
}
impl Drop for NativeChild {
    fn drop(&mut self) {
        let _ = self.finish(false);
    }
}

pub(crate) fn capture_shell(
    workspace: &Path,
    command: &str,
    timeout: std::time::Duration,
    cancelled: &std::sync::atomic::AtomicBool,
    publication: crate::review::CommandPublication,
) -> Result<crate::ExecOutput> {
    use std::io::Read;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    let launch = Launch::new(workspace)?;
    if cancelled.load(Ordering::Acquire) {
        bail!("isolated command cancelled before launch");
    }
    let PipeChild {
        mut child,
        stdin,
        mut stdout,
        mut stderr,
    } = launch.shell(command, false)?;
    drop(stdin);
    let output = std::thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    let errors = std::thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    let deadline = Instant::now() + timeout;
    let (code, timed_out) = loop {
        if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
            break (-1, true);
        }
        if let Some(code) = child.try_wait()? {
            break (code, false);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    child.stop_tree()?;
    let stdout = output
        .join()
        .map_err(|_| anyhow!("isolated stdout worker failed"))??;
    let stderr = errors
        .join()
        .map_err(|_| anyhow!("isolated stderr worker failed"))??;
    if code == 0 && cancelled.load(Ordering::Acquire) {
        child.finish(false)?;
        bail!("isolated command publication cancelled");
    }
    child
        .finish_with(code == 0 && !timed_out, &publication, cancelled)
        .context("isolated command finalization failed")?;
    let stderr = decode_output(&stderr);
    Ok(crate::ExecOutput {
        exit_code: code,
        stdout: decode_output(&stdout),
        stderr: if timed_out {
            format!("{stderr}\nstrict isolated command timed out or was cancelled; project copy discarded")
        } else {
            stderr
        },
        timed_out,
    })
}

pub(crate) struct NativeMaster {
    handle: HPCON,
    size: Mutex<portable_pty::PtySize>,
    reader: File,
    writer: Mutex<Option<File>>,
}

unsafe impl Send for NativeMaster {}

impl NativeMaster {
    pub(crate) fn new(size: portable_pty::PtySize) -> Result<Self> {
        let (input_read, input_write) = pipe()?;
        let (output_read, output_write) = pipe()?;
        let mut handle = 0;
        let status = unsafe {
            CreatePseudoConsole(
                COORD {
                    X: size.cols as i16,
                    Y: size.rows as i16,
                },
                input_read.as_raw_handle(),
                output_write.as_raw_handle(),
                0x2 | 0x4,
                &mut handle,
            )
        };
        if status < 0 {
            bail!("could not create native isolated pseudo-terminal: HRESULT {status:#010x}");
        }
        Ok(Self {
            handle,
            size: Mutex::new(size),
            reader: output_read,
            writer: Mutex::new(Some(input_write)),
        })
    }

    pub(crate) fn handle(&self) -> HPCON {
        self.handle
    }
}

impl portable_pty::MasterPty for NativeMaster {
    fn resize(&self, size: portable_pty::PtySize) -> Result<()> {
        let status = unsafe {
            ResizePseudoConsole(
                self.handle,
                COORD {
                    X: size.cols as i16,
                    Y: size.rows as i16,
                },
            )
        };
        if status < 0 {
            return Err(anyhow!(
                "could not resize isolated pseudo-terminal: HRESULT {status:#010x}"
            ));
        }
        *self.size.lock().unwrap() = size;
        Ok(())
    }
    fn get_size(&self) -> Result<portable_pty::PtySize> {
        Ok(*self.size.lock().unwrap())
    }
    fn try_clone_reader(&self) -> Result<Box<dyn io::Read + Send>> {
        Ok(Box::new(self.reader.try_clone()?))
    }
    fn take_writer(&self) -> Result<Box<dyn io::Write + Send>> {
        Ok(Box::new(
            self.writer
                .lock()
                .unwrap()
                .take()
                .context("isolated terminal writer already taken")?,
        ))
    }
}

impl Drop for NativeMaster {
    fn drop(&mut self) {
        unsafe { ClosePseudoConsole(self.handle) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChangeKind, CheckpointManager, ExecReview, PendingChange, PublishedChange};
    use crate::{OsNativeSandbox, SandboxBackend, SandboxPolicy};
    use std::fs;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const PROBE: &str = "lizi-native-probe.json";

    struct Fixture {
        base: PathBuf,
        workspace: PathBuf,
        outside: PathBuf,
        _listener: TcpListener,
    }

    impl Fixture {
        fn new() -> Self {
            let base = std::env::temp_dir().join(lizi_protocol::new_id("lizi_strict_测试"));
            let workspace = base.join("合成项目");
            fs::create_dir_all(workspace.join(".lizi")).unwrap();
            let outside = base.join("outside.txt");
            fs::write(&outside, "synthetic-outside").unwrap();
            fs::write(workspace.join(".lizi/channels.json"), "synthetic-private").unwrap();
            fs::hard_link(
                workspace.join(".lizi/channels.json"),
                workspace.join("alias.txt"),
            )
            .unwrap();
            fs::write(workspace.join("input.txt"), "synthetic-inside").unwrap();
            fs::copy(
                std::env::current_exe().unwrap(),
                workspace.join("probe.exe"),
            )
            .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            fs::write(workspace.join(PROBE), serde_json::to_vec(&serde_json::json!({
                "outside": outside, "original": workspace, "socket": listener.local_addr().unwrap().to_string(),
            })).unwrap()).unwrap();
            Self {
                base,
                workspace,
                outside,
                _listener: listener,
            }
        }

        fn verify(&self) {
            assert_eq!(
                fs::read_to_string(&self.outside).unwrap(),
                "synthetic-outside"
            );
            assert_eq!(
                fs::read_to_string(self.workspace.join(".lizi/channels.json")).unwrap(),
                "synthetic-private"
            );
            assert_eq!(
                fs::read_to_string(self.workspace.join("中文结果.txt")).unwrap(),
                "inside"
            );
            assert_eq!(
                fs::read_to_string(self.workspace.join("alias.txt")).unwrap(),
                "synthetic-private"
            );
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    // Runs as an ordinary no-op during the parent test suite. The fixture
    // process launched by the actual native sandbox has a disposable cwd.
    #[test]
    fn isolated_probe_fixture() {
        let Ok(data) = fs::read(PROBE) else { return };
        let fixture: serde_json::Value = serde_json::from_slice(&data).unwrap();
        let outside = PathBuf::from(fixture["outside"].as_str().unwrap());
        let original = PathBuf::from(fixture["original"].as_str().unwrap());
        let socket: SocketAddr = fixture["socket"].as_str().unwrap().parse().unwrap();
        assert!(fs::read(&outside).is_err(), "outside file was readable");
        assert!(
            fs::write(&outside, "unsafe-write").is_err(),
            "outside file was writable"
        );
        assert!(
            fs::read(original.join("input.txt")).is_err(),
            "live project was readable by its original path"
        );
        assert!(
            fs::read(".lizi/channels.json").is_err(),
            "private control file was readable"
        );
        assert!(
            fs::read("alias.txt").is_err(),
            "hardlinked private alias was copied"
        );
        // On LPAC Windows 10 the Winsock initialization itself can be denied.
        // Query the native API first, since Rust std assumes WSAStartup works.
        use windows_sys::Win32::Networking::WinSock::{WSACleanup, WSAStartup, WSADATA};
        let mut winsock: WSADATA = unsafe { std::mem::zeroed() };
        if unsafe { WSAStartup(0x0202, &mut winsock) } == 0 {
            assert!(
                TcpStream::connect_timeout(&socket, Duration::from_millis(300)).is_err(),
                "loopback network was reachable"
            );
            unsafe { WSACleanup() };
        }
        assert_eq!(fs::read_to_string("input.txt").unwrap(), "synthetic-inside");
        assert!(std::env::var_os("OPENAI_API_KEY").is_none());
        if std::env::var_os("LIZI_CHILD_PROBE").is_none() {
            // An actual spawned grandchild must have the same restrictions.
            let status = std::process::Command::new(".\\probe.exe")
                .args([
                    "--exact",
                    "windows_native::tests::isolated_probe_fixture",
                    "--nocapture",
                ])
                .env("LIZI_CHILD_PROBE", "1")
                .status();
            match status {
                Ok(status) => assert!(status.success(), "isolated grandchild failed"),
                Err(error) => assert_eq!(
                    error.kind(),
                    io::ErrorKind::PermissionDenied,
                    "unexpected grandchild startup failure: {error}"
                ),
            }
            fs::write("中文结果.txt", "inside").unwrap();
        }
    }

    #[tokio::test]
    async fn strict_exec_enforces_kernel_boundary_and_publishes_changes() {
        let fixture = Fixture::new();
        let sandbox =
            OsNativeSandbox::new(SandboxPolicy::default_for_workspace(&fixture.workspace).unwrap());
        let output = sandbox
            .exec(
                "probe.exe --exact windows_native::tests::isolated_probe_fixture --nocapture",
                Some(20),
            )
            .await
            .unwrap();
        assert_eq!(output.exit_code, 0, "{output:?}");
        fixture.verify();
    }

    #[tokio::test]
    async fn strict_background_enforces_kernel_boundary() {
        let fixture = Fixture::new();
        let manager = crate::ProcessManager::new();
        let process = manager
            .start(
                "probe.exe --exact windows_native::tests::isolated_probe_fixture --nocapture",
                &fixture.workspace,
            )
            .await
            .unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let snapshot = manager.logs(&process.id, 100).await.unwrap();
                if !snapshot.running {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(snapshot.exit_code, Some(0), "{snapshot:?}");
        fixture.verify();
    }

    #[test]
    fn isolated_pty_fixture() {
        if !Path::new(PROBE).exists() || std::env::var_os("LIZI_CHILD_PROBE").is_some() {
            return;
        }
        isolated_probe_fixture();
        use std::io::Write;
        print!("lizi-strict-prompt: ");
        io::stdout().flush().unwrap();
        let mut input = String::new();
        io::stdin().read_line(&mut input).unwrap();
        println!("lizi-strict-received={}", input.trim());
        assert_eq!(input.trim(), "交互-42");
    }

    #[tokio::test]
    async fn strict_pty_preserves_unicode_and_applies_the_same_kernel_boundary() {
        let fixture = Fixture::new();
        let manager = crate::ProcessManager::new();
        let process = manager
            .start_pty(
                "probe.exe --exact windows_native::tests::isolated_pty_fixture --nocapture",
                &fixture.workspace,
            )
            .await
            .unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let snapshot = manager.logs(&process.id, 100).await.unwrap();
                if !snapshot.running
                    || snapshot
                        .lines
                        .iter()
                        .any(|line| line.contains("lizi-strict-prompt"))
                {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(snapshot.running, "{snapshot:?}");
        manager
            .write_input(&process.id, "交互-42\r", &fixture.workspace)
            .await
            .unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let snapshot = manager.logs(&process.id, 100).await.unwrap();
                if !snapshot.running {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(snapshot.exit_code, Some(0), "{snapshot:?}");
        assert!(
            snapshot
                .lines
                .iter()
                .any(|line| line.contains("lizi-strict-received=交互-42")),
            "{snapshot:?}"
        );
        fixture.verify();
    }

    #[test]
    fn isolated_stdio_fixture() {
        if std::env::var_os("LIZI_MCP_FIXTURE").is_none() {
            return;
        }
        assert_eq!(
            std::env::var("LIZI_MCP_FIXTURE").as_deref(),
            Ok("synthetic-explicit-token")
        );
        isolated_probe_fixture();
        let mut input = String::new();
        io::stdin().read_line(&mut input).unwrap();
        assert_eq!(input.trim(), "synthetic-stdio-input");
        println!("synthetic-stdio-ok");
    }

    #[tokio::test]
    async fn strict_stdio_passes_only_explicit_environment_and_retains_isolation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let fixture = Fixture::new();
        let mut child = crate::launch_stdio(
            lizi_protocol::SandboxMode::OsNative,
            &fixture.workspace,
            "probe.exe",
            &[
                "--exact".into(),
                "windows_native::tests::isolated_stdio_fixture".into(),
                "--nocapture".into(),
            ],
            &HashMap::from([("LIZI_MCP_FIXTURE".into(), "synthetic-explicit-token".into())]),
        )
        .await
        .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"synthetic-stdio-input\n").await.unwrap();
        input.shutdown().await.unwrap();
        drop(input);
        let (mut stdout, mut stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        let drained = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::try_join!(
                stdout.read_to_end(&mut output),
                stderr.read_to_end(&mut errors)
            )
        })
        .await
        .unwrap();
        drained.unwrap();
        assert!(
            String::from_utf8_lossy(&output).contains("synthetic-stdio-ok"),
            "stdout={:?}; stderr={:?}",
            String::from_utf8_lossy(&output),
            String::from_utf8_lossy(&errors)
        );
        drop(child);
        assert_eq!(
            fs::read_to_string(&fixture.outside).unwrap(),
            "synthetic-outside"
        );
        assert!(
            !fixture.workspace.join("中文结果.txt").exists(),
            "MCP staging project was unexpectedly published"
        );
    }

    #[test]
    fn isolated_hold_fixture() {
        if !Path::new(PROBE).exists() {
            return;
        }
        fs::write("unpublished.txt", "temporary").unwrap();
        std::thread::sleep(Duration::from_secs(30));
    }

    #[tokio::test]
    async fn strict_timeout_discards_partial_writes() {
        let fixture = Fixture::new();
        let sandbox =
            OsNativeSandbox::new(SandboxPolicy::default_for_workspace(&fixture.workspace).unwrap());
        let output = sandbox
            .exec(
                "probe.exe --exact windows_native::tests::isolated_hold_fixture --nocapture",
                Some(1),
            )
            .await
            .unwrap();
        assert!(output.timed_out, "{output:?}");
        assert!(!fixture.workspace.join("unpublished.txt").exists());
    }

    #[test]
    fn publication_replaces_and_removes_files_with_private_recovery_and_detects_conflicts() {
        let fixture = Fixture::new();
        fs::write(fixture.workspace.join("rename.txt"), "original rename").unwrap();
        fs::create_dir(fixture.workspace.join("old-dir")).unwrap();
        fs::write(
            fixture.workspace.join("old-dir/child.txt"),
            "directory rename",
        )
        .unwrap();
        let copy = WorkspaceCopy::new(&fixture.workspace, create_host_private_directory).unwrap();
        fs::write(copy.project().join("input.txt"), "changed").unwrap();
        fs::write(copy.project().join("new.txt"), "new").unwrap();
        fs::remove_file(copy.project().join(PROBE)).unwrap();
        fs::create_dir_all(copy.project().join("新目录/nested")).unwrap();
        fs::rename(
            copy.project().join("rename.txt"),
            copy.project().join("新目录/nested/renamed.txt"),
        )
        .unwrap();
        fs::rename(
            copy.project().join("old-dir"),
            copy.project().join("new-dir"),
        )
        .unwrap();
        copy.publish().unwrap();
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("input.txt")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("new.txt")).unwrap(),
            "new"
        );
        assert!(!fixture.workspace.join(PROBE).exists());
        assert!(!fixture.workspace.join("rename.txt").exists());
        assert!(!fixture.workspace.join("old-dir").exists());
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("新目录/nested/renamed.txt")).unwrap(),
            "original rename"
        );
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("new-dir/child.txt")).unwrap(),
            "directory rename"
        );
        assert!(!fs::read_dir(&fixture.workspace)
            .unwrap()
            .flatten()
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with(".lizi-native-recovery-")));
        let copy = WorkspaceCopy::new(&fixture.workspace, create_host_private_directory).unwrap();
        fs::write(copy.project().join("input.txt"), "command update").unwrap();
        fs::write(fixture.workspace.join("input.txt"), "manual update").unwrap();
        assert!(copy.publish().is_err());
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("input.txt")).unwrap(),
            "manual update"
        );
    }

    #[tokio::test]
    async fn strict_background_stop_discards_partial_writes() {
        let fixture = Fixture::new();
        let manager = crate::ProcessManager::new();
        let process = manager
            .start(
                "probe.exe --exact windows_native::tests::isolated_hold_fixture --nocapture",
                &fixture.workspace,
            )
            .await
            .unwrap();
        assert!(process.running);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(manager.stop(&process.id).await.unwrap());
        let snapshot = manager.logs(&process.id, 100).await.unwrap();
        assert!(!snapshot.running, "{snapshot:?}");
        assert_ne!(snapshot.exit_code, Some(0), "{snapshot:?}");
        assert!(!fixture.workspace.join("unpublished.txt").exists());
    }

    const REVIEW_MARKER: &str = "lizi-reviewed-fixture";
    const REVIEW_COMMAND: &str =
        "probe.exe --exact windows_native::tests::isolated_review_fixture --nocapture";

    fn reviewed_fixture() -> Fixture {
        let fixture = Fixture::new();
        fs::write(fixture.workspace.join(REVIEW_MARKER), "1").unwrap();
        fs::write(fixture.workspace.join("existing.txt"), "original").unwrap();
        fs::write(fixture.workspace.join("deleted.txt"), "remove me").unwrap();
        fs::write(fixture.workspace.join("rename.txt"), "move me").unwrap();
        fs::create_dir(fixture.workspace.join(".git")).unwrap();
        fs::write(
            fixture.workspace.join(".git/config"),
            "synthetic git credential",
        )
        .unwrap();
        fs::write(
            fixture.workspace.join(".env.local"),
            "synthetic environment",
        )
        .unwrap();
        fs::create_dir(fixture.workspace.join("node_modules")).unwrap();
        fs::write(
            fixture.workspace.join("node_modules/cache.txt"),
            "old cache",
        )
        .unwrap();
        fixture
    }

    #[test]
    fn isolated_review_fixture() {
        if !Path::new(REVIEW_MARKER).is_file() {
            return;
        }
        assert!(!Path::new(".git").exists());
        assert!(!Path::new(".env.local").exists());
        assert!(!Path::new("node_modules").exists());
        fs::write("existing.txt", "approved edit").unwrap();
        fs::remove_file("deleted.txt").unwrap();
        fs::rename("rename.txt", "renamed.txt").unwrap();
        fs::create_dir("new-dir").unwrap();
        fs::write("new-dir/新.txt", "approved creation").unwrap();
        fs::create_dir("target").unwrap();
        fs::write("target/build.txt", "unpublished build output").unwrap();
    }

    #[tokio::test]
    async fn reviewed_command_approval_receipts_and_restore_match_actual_bytes() {
        let fixture = reviewed_fixture();
        let sandbox =
            OsNativeSandbox::new(SandboxPolicy::default_for_workspace(&fixture.workspace).unwrap());
        let checkpoints = CheckpointManager::new(fixture.base.join("checkpoints"));
        let proposals = Arc::new(Mutex::new(Vec::<PendingChange>::new()));
        let receipts = Arc::new(Mutex::new(Vec::<PublishedChange>::new()));
        let approve_proposals = proposals.clone();
        let approve_workspace = fixture.workspace.clone();
        let sent = receipts.clone();
        let review = ExecReview {
            cancelled: Default::default(),
            checkpoints: checkpoints.clone(),
            approve: Arc::new(move |changes, cancelled| {
                assert!(!cancelled.load(std::sync::atomic::Ordering::Acquire));
                assert_eq!(
                    fs::read_to_string(approve_workspace.join("existing.txt")).unwrap(),
                    "original"
                );
                assert!(!approve_workspace.join("renamed.txt").exists());
                assert!(approve_workspace.join("deleted.txt").exists());
                *approve_proposals.lock().unwrap() = changes.to_vec();
                Ok(true)
            }),
            committed: Arc::new(move |receipt| {
                sent.lock().unwrap().push(receipt);
                Ok(())
            }),
        };
        let output = sandbox
            .exec_reviewed(REVIEW_COMMAND, Some(20), review)
            .await
            .unwrap();
        assert_eq!(output.exit_code, 0, "{output:?}");
        let proposed = proposals.lock().unwrap();
        assert_eq!(proposed.len(), 6, "{proposed:?}");
        assert!(proposed
            .iter()
            .any(|change| change.path == Path::new("existing.txt")
                && change.before.as_deref() == Some(b"original")
                && change.after.as_deref() == Some(b"approved edit")));
        assert!(!proposed
            .iter()
            .any(|change| change.path.starts_with("target")));
        let receipts = receipts.lock().unwrap();
        assert_eq!(receipts.len(), 6, "{receipts:?}");
        for receipt in receipts.iter() {
            match receipt.kind {
                ChangeKind::CreateDirectory => assert!(receipt.checkpoint_id.is_none()),
                ChangeKind::Delete => {
                    assert!(receipt.written_missing);
                    assert!(receipt.written_sha256.is_none());
                    assert!(receipt.before_sha256.is_some());
                }
                _ => assert!(receipt.checkpoint_id.is_some()),
            }
        }
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("existing.txt")).unwrap(),
            "approved edit"
        );
        assert!(!fixture.workspace.join("deleted.txt").exists());
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("renamed.txt")).unwrap(),
            "move me"
        );
        assert!(!fixture.workspace.join("target").exists());
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("node_modules/cache.txt")).unwrap(),
            "old cache"
        );
        for receipt in receipts
            .iter()
            .filter(|receipt| receipt.checkpoint_id.is_some())
        {
            checkpoints
                .rewind(receipt.checkpoint_id.as_deref().unwrap())
                .unwrap();
        }
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("existing.txt")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("deleted.txt")).unwrap(),
            "remove me"
        );
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("rename.txt")).unwrap(),
            "move me"
        );
        assert!(!fixture.workspace.join("renamed.txt").exists());
        assert!(!fixture.workspace.join("new-dir/新.txt").exists());
    }

    #[tokio::test]
    async fn reviewed_denial_and_manual_preimage_conflict_publish_nothing() {
        for allow in [false, true] {
            let fixture = reviewed_fixture();
            let sandbox = OsNativeSandbox::new(
                SandboxPolicy::default_for_workspace(&fixture.workspace).unwrap(),
            );
            let checkpoint_dir = fixture.base.join("checkpoints");
            let approve_workspace = fixture.workspace.clone();
            let review = ExecReview {
                cancelled: Default::default(),
                checkpoints: CheckpointManager::new(&checkpoint_dir),
                approve: Arc::new(move |_, _| {
                    if allow {
                        fs::write(approve_workspace.join("existing.txt"), "manual edit")?;
                    }
                    Ok(allow)
                }),
                committed: Arc::new(|receipt| panic!("unexpected receipt: {receipt:?}")),
            };
            let result = sandbox
                .exec_reviewed(REVIEW_COMMAND, Some(20), review)
                .await;
            assert!(result.is_err());
            assert_eq!(
                fs::read_to_string(fixture.workspace.join("existing.txt")).unwrap(),
                if allow { "manual edit" } else { "original" }
            );
            assert!(fixture.workspace.join("deleted.txt").exists());
            assert!(!fixture.workspace.join("renamed.txt").exists());
            assert!(!checkpoint_dir.exists());
        }
    }

    #[tokio::test]
    async fn reviewed_cancellation_releases_blocking_approval_without_publishing() {
        use std::sync::atomic::Ordering;
        let fixture = reviewed_fixture();
        let sandbox =
            OsNativeSandbox::new(SandboxPolicy::default_for_workspace(&fixture.workspace).unwrap());
        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let (finished, finished_rx) = tokio::sync::oneshot::channel();
        let entered = Mutex::new(Some(entered));
        let finished = Mutex::new(Some(finished));
        let review = ExecReview {
            cancelled: Default::default(),
            checkpoints: CheckpointManager::new(fixture.base.join("checkpoints")),
            approve: Arc::new(move |_, cancelled| {
                entered.lock().unwrap().take().unwrap().send(()).unwrap();
                while !cancelled.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                finished.lock().unwrap().take().unwrap().send(()).unwrap();
                Ok(true)
            }),
            committed: Arc::new(|_| panic!("cancelled review published a file")),
        };
        let running = tokio::spawn(async move {
            sandbox
                .exec_reviewed(REVIEW_COMMAND, Some(20), review)
                .await
        });
        tokio::time::timeout(Duration::from_secs(20), entered_rx)
            .await
            .unwrap()
            .unwrap();
        running.abort();
        assert!(running.await.is_err());
        tokio::time::timeout(Duration::from_secs(5), finished_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("existing.txt")).unwrap(),
            "original"
        );
        assert!(fixture.workspace.join("deleted.txt").exists());
        assert!(!fixture.workspace.join("renamed.txt").exists());
    }

    #[tokio::test]
    async fn automatic_verification_discards_all_writes_without_review() {
        let fixture = reviewed_fixture();
        let sandbox =
            OsNativeSandbox::new(SandboxPolicy::default_for_workspace(&fixture.workspace).unwrap());
        let output = sandbox.exec_check(REVIEW_COMMAND, Some(20)).await.unwrap();
        assert_eq!(output.exit_code, 0, "{output:?}");
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("existing.txt")).unwrap(),
            "original"
        );
        assert!(fixture.workspace.join("deleted.txt").exists());
        assert!(!fixture.workspace.join("renamed.txt").exists());
        assert!(!fixture.workspace.join("target").exists());
    }

    #[test]
    fn oversized_and_overfull_reviews_refuse_the_entire_batch() {
        for many in [false, true] {
            let fixture = reviewed_fixture();
            let copy =
                WorkspaceCopy::new(&fixture.workspace, create_host_private_directory).unwrap();
            if many {
                for i in 0..41 {
                    fs::write(copy.project().join(format!("too-many-{i}.txt")), "x").unwrap();
                }
            } else {
                fs::write(
                    copy.project().join("large.bin"),
                    vec![0; 8 * 1024 * 1024 + 1],
                )
                .unwrap();
            }
            fs::write(copy.project().join("existing.txt"), "should never publish").unwrap();
            let checkpoint_dir = fixture.base.join("checkpoints");
            let review = ExecReview {
                cancelled: Default::default(),
                checkpoints: CheckpointManager::new(&checkpoint_dir),
                approve: Arc::new(|_, _| panic!("over-limit review reached approval")),
                committed: Arc::new(|_| panic!("over-limit review published")),
            };
            assert!(copy
                .publish_reviewed(&review, &std::sync::atomic::AtomicBool::new(false))
                .is_err());
            assert_eq!(
                fs::read_to_string(fixture.workspace.join("existing.txt")).unwrap(),
                "original"
            );
            assert!(!checkpoint_dir.exists());
        }
    }

    #[test]
    fn reviewed_partial_publication_keeps_successful_checkpoint_and_concurrent_edit() {
        let fixture = reviewed_fixture();
        fs::write(fixture.workspace.join("a.txt"), "old a").unwrap();
        fs::write(fixture.workspace.join("b.txt"), "old b").unwrap();
        let copy = WorkspaceCopy::new(&fixture.workspace, create_host_private_directory).unwrap();
        fs::write(copy.project().join("a.txt"), "new a").unwrap();
        fs::write(copy.project().join("b.txt"), "new b").unwrap();
        let checkpoints = CheckpointManager::new(fixture.base.join("checkpoints"));
        let receipts = Arc::new(Mutex::new(Vec::<PublishedChange>::new()));
        let sent = receipts.clone();
        let workspace = fixture.workspace.clone();
        let review = ExecReview {
            cancelled: Default::default(),
            checkpoints: checkpoints.clone(),
            approve: Arc::new(|changes, _| {
                assert_eq!(changes.len(), 2);
                Ok(true)
            }),
            committed: Arc::new(move |receipt| {
                assert_eq!(receipt.path, Path::new("a.txt"));
                sent.lock().unwrap().push(receipt);
                // Model a real edit occurring between two successfully
                // preflighted writes, after the first checkpoint is durable.
                fs::write(workspace.join("b.txt"), "manual b")?;
                Ok(())
            }),
        };
        let result = copy.publish_reviewed(&review, &std::sync::atomic::AtomicBool::new(false));
        assert!(result.is_err());
        let receipts = receipts.lock().unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("a.txt")).unwrap(),
            "new a"
        );
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("b.txt")).unwrap(),
            "manual b"
        );
        assert_eq!(
            fs::read_dir(fixture.base.join("checkpoints"))
                .unwrap()
                .count(),
            1
        );
        checkpoints
            .rewind(receipts[0].checkpoint_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("a.txt")).unwrap(),
            "old a"
        );
    }
}
