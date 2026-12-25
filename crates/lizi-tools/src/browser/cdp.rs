use super::proxy::Target;
use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use lizi_sandbox::strip_sensitive_process_env;
use reqwest::Url;
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    net::TcpStream,
    process::{Child, Command},
    task::JoinHandle,
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Profile {
    root: PathBuf,
    data: PathBuf,
}

impl Profile {
    fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("lizi-browser-{}", Uuid::new_v4()));
        std::fs::create_dir(&root)?;
        let profile = Self {
            data: root.join("profile"),
            root,
        };
        std::fs::create_dir(&profile.data)?;
        Ok(profile)
    }

    #[cfg(windows)]
    fn configure_environment(&self, command: &mut std::process::Command) -> Result<()> {
        use std::path::{Component, Prefix};
        // Windows known-folder APIs expand USERPROFILE when locating AppData.
        // Chrome refuses DevTools if it cannot verify that the requested profile
        // differs from its OS default. Give only this child a complete, separate
        // home layout, including the directories known-folder lookup expects.
        let home = self.root.join("host-home");
        let local = home.join("AppData/Local");
        let roaming = home.join("AppData/Roaming");
        let temp = self.root.join("temp");
        for path in [
            &local,
            &roaming,
            &temp,
            &home.join("Documents"),
            &home.join("Downloads"),
        ] {
            std::fs::create_dir_all(path)?;
        }
        command
            .env("USERPROFILE", &home)
            .env("HOME", &home)
            .env("LOCALAPPDATA", &local)
            .env("APPDATA", &roaming)
            .env("TEMP", &temp)
            .env("TMP", &temp)
            .env("TMPDIR", &temp);
        let mut components = home.components();
        if let Some(Component::Prefix(prefix)) = components.next() {
            if let Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) = prefix.kind() {
                command
                    .env("HOMEDRIVE", format!("{}:", char::from(drive)))
                    .env("HOMEPATH", components.as_path());
            }
        }
        Ok(())
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        // The randomly generated directory was created by this run, never supplied
        // by the model or taken from an installed browser profile.
        // Chromium may have exited its root process while an isolated renderer
        // or crash reporter is still releasing filesystem handles (especially
        // on Windows/Edge). Give the temporary directory bounded cleanup time.
        for _ in 0..20 {
            if std::fs::remove_dir_all(&self.root).is_ok() || !self.root.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

pub(crate) struct Browser {
    pub name: String,
    socket: Socket,
    id: u64,
    session: String,
    frame: String,
    document_status: Option<u16>,
    target: Target,
    child: Child,
    _diagnostics: StartupDiagnostics,
    _profile: Profile,
}

impl Browser {
    pub async fn start(proxy: SocketAddr, target: Target, width: u32, height: u32) -> Result<Self> {
        let executables = browser_executables();
        if executables.is_empty() {
            bail!("未找到 Chrome 或 Microsoft Edge 浏览器，请安装其中一个后重试");
        }
        let mut failures = Vec::new();
        for executable in executables {
            match Self::start_with_executable(&executable, proxy, target.clone(), width, height)
                .await
            {
                Ok(browser) => return Ok(browser),
                Err(error) => {
                    if error.to_string().contains("disallowed by the system admin") {
                        return Err(error);
                    }
                    failures.push(format!(
                        "{}: {error:#}",
                        executable.file_name().unwrap_or_default().to_string_lossy()
                    ));
                }
            }
        }
        bail!(
            "could not initialize installed browsers: {}",
            failures.join("; ")
        )
    }

    async fn start_with_executable(
        executable: &Path,
        proxy: SocketAddr,
        target: Target,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let profile = Profile::new()?;
        // If browser-level download denial is unavailable during startup, the
        // disposable profile still keeps any default destination in its own tree.
        let preferences = profile.data.join("Default");
        std::fs::create_dir(&preferences)?;
        std::fs::create_dir(profile.data.join("downloads"))?;
        std::fs::write(
            preferences.join("Preferences"),
            serde_json::to_vec(&json!({
                "download":{"default_directory":profile.data.join("downloads"),"prompt_for_download":true}
            }))?,
        )?;
        let mut command = std::process::Command::new(executable);
        strip_sensitive_process_env(&mut command);
        #[cfg(windows)]
        profile.configure_environment(&mut command)?;
        command
            .arg(format!("--user-data-dir={}", profile.data.display()))
            .arg("--headless=new")
            .arg("--remote-debugging-address=127.0.0.1")
            .arg("--remote-debugging-port=0")
            .arg(format!("--proxy-server=http://{proxy}"))
            .arg("--proxy-bypass-list=<-loopback>")
            .arg("--disable-quic")
            .arg("--force-webrtc-ip-handling-policy=disable_non_proxied_udp")
            // Chromium also applies host mapping to the proxy endpoint itself.
            // Exclude only our numeric loopback proxy host; HTTP requests still
            // use the explicit proxy because its bypass list excludes nothing.
            .arg("--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-extensions")
            .arg("--disable-background-networking")
            .arg("--disable-component-update")
            .arg("--disable-sync")
            .arg("--disable-default-apps")
            .arg("--no-pings")
            .arg("--metrics-recording-only")
            .arg("--disable-features=OptimizationHints,MediaRouter")
            .arg("--enable-logging=stderr")
            .arg(format!("--window-size={width},{height}"))
            .arg("about:blank")
            .current_dir(&profile.data)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = Command::from(command)
            .kill_on_drop(true)
            .spawn()
            .context("could not start disposable browser")?;
        let diagnostics = StartupDiagnostics::capture(&mut child)?;
        let endpoint = match tokio::time::timeout(
            Duration::from_secs(15),
            devtools_endpoint(&profile.data, &mut child, &diagnostics),
        )
        .await
        {
            Ok(Ok(endpoint)) => endpoint,
            Ok(Err(error)) => {
                stop_child(&mut child).await;
                return Err(diagnostics.error(&profile.root, &format!("{error:#}")));
            }
            Err(_) => {
                stop_child(&mut child).await;
                return Err(diagnostics.error(&profile.root, "browser startup timed out"));
            }
        };
        let (socket, _) =
            match tokio::time::timeout(Duration::from_secs(5), connect_async(endpoint)).await {
                Ok(Ok(socket)) => socket,
                Ok(Err(error)) => {
                    stop_child(&mut child).await;
                    return Err(error).context("could not connect to disposable browser");
                }
                Err(_) => {
                    stop_child(&mut child).await;
                    bail!("DevTools connection timed out");
                }
            };
        let mut browser = Self {
            name: String::new(),
            socket,
            id: 0,
            session: String::new(),
            frame: String::new(),
            document_status: None,
            target,
            child,
            _diagnostics: diagnostics,
            _profile: profile,
        };
        let setup = tokio::time::timeout(Duration::from_secs(10), async {
            let version = browser
                .command("Browser.getVersion", json!({}), false)
                .await?;
            browser.name = version["product"]
                .as_str()
                .unwrap_or("Chromium")
                .to_string();
            browser
                .command(
                    "Browser.setDownloadBehavior",
                    json!({"behavior":"deny"}),
                    false,
                )
                .await?;
            let target = browser
                .command("Target.createTarget", json!({"url":"about:blank"}), false)
                .await?;
            let target_id = target["targetId"]
                .as_str()
                .context("DevTools did not return a page target")?;
            let attached = browser
                .command(
                    "Target.attachToTarget",
                    json!({"targetId":target_id,"flatten":true}),
                    false,
                )
                .await?;
            browser.session = attached["sessionId"]
                .as_str()
                .context("DevTools did not attach to the page")?
                .to_string();
            browser.command("Page.enable", json!({}), true).await?;
            browser.command("Network.enable", json!({}), true).await?;
            browser
                .command(
                    "Network.setBypassServiceWorker",
                    json!({"bypass":true}),
                    true,
                )
                .await?;
            browser
                .command(
                    "Fetch.enable",
                    json!({"patterns":[{"urlPattern":"*","requestStage":"Request"}]}),
                    true,
                )
                .await?;
            browser
                .command(
                    "Page.addScriptToEvaluateOnNewDocument",
                    json!({"source": DOCUMENT_RESTRICTIONS}),
                    true,
                )
                .await?;
            let tree = browser
                .command("Page.getFrameTree", json!({}), true)
                .await?;
            browser.frame = tree["frameTree"]["frame"]["id"]
                .as_str()
                .context("DevTools page has no main frame")?
                .to_string();
            browser
                .command(
                    "Emulation.setDeviceMetricsOverride",
                    json!({"width":width,"height":height,"deviceScaleFactor":1,"mobile":false}),
                    true,
                )
                .await?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        match setup {
            Ok(Ok(())) => Ok(browser),
            Ok(Err(error)) => {
                browser.close().await;
                Err(error)
            }
            Err(_) => {
                browser.close().await;
                Err(anyhow!("DevTools setup timed out"))
            }
        }
    }

    async fn command(&mut self, method: &str, params: Value, page: bool) -> Result<Value> {
        self.id += 1;
        let id = self.id;
        let mut request = json!({"id":id,"method":method,"params":params});
        if page {
            request["sessionId"] = json!(self.session);
        }
        self.socket
            .send(Message::Text(request.to_string().into()))
            .await?;
        while let Some(message) = self.socket.next().await {
            let message = message?;
            if let Message::Text(data) = message {
                let message: Value = serde_json::from_str(&data)?;
                if message["id"].as_u64() == Some(id) {
                    if let Some(error) = message.get("error") {
                        bail!(
                            "DevTools {method}: {}",
                            error["message"].as_str().unwrap_or("command failed")
                        );
                    }
                    return Ok(message["result"].clone());
                }
                if message["sessionId"].as_str() == Some(&self.session) {
                    match message["method"].as_str() {
                        Some("Fetch.requestPaused") => {
                            let params = &message["params"];
                            let allowed = params["request"]["url"]
                                .as_str()
                                .and_then(|url| Url::parse(url).ok())
                                .is_some_and(|url| {
                                    self.target.allows_request(
                                        &url,
                                        params["request"]["method"].as_str().unwrap_or(""),
                                        params["resourceType"] == "Document",
                                    )
                                });
                            let (method, parameters) = if allowed {
                                (
                                    "Fetch.continueRequest",
                                    json!({"requestId":params["requestId"]}),
                                )
                            } else {
                                (
                                    "Fetch.failRequest",
                                    json!({"requestId":params["requestId"],"errorReason":"BlockedByClient"}),
                                )
                            };
                            self.send_page_event_command(method, parameters).await?;
                        }
                        Some("Page.frameRequestedNavigation")
                            if message["params"]["frameId"].as_str() == Some(&self.frame) =>
                        {
                            if message["params"]["url"]
                                .as_str()
                                .and_then(|url| Url::parse(url).ok())
                                .is_none_or(|url| !self.target.allows(&url))
                            {
                                self.send_page_event_command("Page.stopLoading", json!({}))
                                    .await?;
                            }
                        }
                        Some("Network.responseReceived")
                            if message["params"]["type"] == "Document"
                                && message["params"]["frameId"].as_str() == Some(&self.frame) =>
                        {
                            self.document_status = message["params"]["response"]["status"]
                                .as_f64()
                                .map(|status| status as u16);
                        }
                        Some("Page.javascriptDialogOpening") => {
                            // Dialogs would otherwise stall the isolated target and
                            // make the failure screenshot unavailable.
                            self.send_page_event_command(
                                "Page.handleJavaScriptDialog",
                                json!({"accept":false}),
                            )
                            .await?;
                        }
                        _ => {}
                    }
                }
            }
        }
        bail!("DevTools browser connection closed")
    }

    async fn send_page_event_command(&mut self, method: &str, params: Value) -> Result<()> {
        self.id += 1;
        let request =
            json!({"id":self.id,"method":method,"params":params,"sessionId":self.session});
        self.socket
            .send(Message::Text(request.to_string().into()))
            .await?;
        Ok(())
    }

    async fn evaluate(&mut self, expression: String) -> Result<Value> {
        let world = self
            .command(
                "Page.createIsolatedWorld",
                json!({"frameId":self.frame,"worldName":"lizi-check"}),
                true,
            )
            .await?;
        let context_id = world["executionContextId"]
            .as_u64()
            .context("could not create a page inspection context")?;
        let result = self.command("Runtime.evaluate", json!({"expression":expression,"contextId":context_id,"returnByValue":true,"awaitPromise":false}), true).await?;
        if let Some(exception) = result.get("exceptionDetails") {
            bail!(
                "page operation failed: {}",
                exception["exception"]["description"]
                    .as_str()
                    .or_else(|| exception["text"].as_str())
                    .unwrap_or("JavaScript exception")
                    .chars()
                    .take(300)
                    .collect::<String>()
            );
        }
        Ok(result["result"]["value"].clone())
    }

    pub async fn navigate(&mut self, url: &str) -> Result<()> {
        self.document_status = None;
        let result = self
            .command("Page.navigate", json!({"url":url}), true)
            .await?;
        if let Some(error) = result["errorText"].as_str() {
            bail!("navigation failed: {error}");
        }
        if let Some(frame) = result["frameId"].as_str() {
            self.frame = frame.to_string();
        }
        if result["isDownload"] == true {
            bail!("the selected address returned a download");
        }
        // Network.responseReceived and the document context can arrive just after
        // the navigation acknowledgement; wait for the new document to settle.
        tokio::time::sleep(Duration::from_millis(150)).await;
        Ok(())
    }

    pub async fn ensure_page(&mut self, target: &Target) -> Result<()> {
        loop {
            if let Some(status) = self.child.try_wait()? {
                bail!("browser exited during run ({status})");
            }
            if let Ok(state) = self
                .evaluate("({url:location.href, ready:document.readyState})".into())
                .await
            {
                if let Some(url) = state["url"]
                    .as_str()
                    .and_then(|value| Url::parse(value).ok())
                {
                    if url.as_str() != "about:blank" {
                        if !target.allows(&url) {
                            bail!("navigation left the permitted project origin");
                        }
                        if self.document_status.is_some_and(|status| status >= 400) {
                            bail!("page returned HTTP {}", self.document_status.unwrap());
                        }
                        if state["ready"] == "complete" {
                            return Ok(());
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub async fn inspect(&mut self, selector: Option<&str>) -> Result<String> {
        let selector = json!(selector).to_string();
        let script = format!(
            r#"(() => {{
            {VISIBLE}
            const selector = {selector};
            if (selector !== null) {{
                const nodes = document.querySelectorAll(selector);
                if (nodes.length !== 1) return {{error:'Selector matched '+nodes.length+' elements'}};
                return {{tag:nodes[0].tagName, visible:visible(nodes[0]), text:(nodes[0].innerText || '').slice(0,1800)}};
            }}
            const elements = [...document.querySelectorAll('button,a[href],input,textarea,select,[role=button],[contenteditable=true]')].filter(visible).slice(0,12).map(e => ({{tag:e.tagName, id:e.id || undefined, name:e.getAttribute('name') || undefined, label:(e.innerText || e.getAttribute('aria-label') || e.getAttribute('placeholder') || '').slice(0,110)}}));
            return {{title:document.title, url:location.href, text:(document.body?.innerText || '').slice(0,1800), elements}};
        }})()"#
        );
        let result = self.evaluate(script).await?;
        if let Some(error) = result["error"].as_str() {
            bail!("{error}");
        }
        Ok(serde_json::to_string(&result)?)
    }

    pub async fn wait_for(&mut self, selector: Option<&str>, text: Option<&str>) -> Result<()> {
        let selector = json!(selector).to_string();
        let text = json!(text).to_string();
        let script = format!(
            r#"(() => {{
            {VISIBLE}
            const selector={selector}, expected={text};
            const nodes=selector===null ? [document.body] : document.querySelectorAll(selector);
            if (nodes.length>1) return {{error:'Selector matched '+nodes.length+' elements'}};
            const node=nodes[0];
            return {{found:!!node && visible(node) && (expected===null || (node.innerText || '').includes(expected))}};
        }})()"#
        );
        loop {
            let result = self.evaluate(script.clone()).await?;
            if let Some(error) = result["error"].as_str() {
                bail!("{error}");
            }
            if result["found"] == true {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }

    pub async fn click(&mut self, selector: &str) -> Result<()> {
        self.wait_for(Some(selector), None).await?;
        let selector = json!(selector).to_string();
        let script = format!(
            r#"(() => {{
            {VISIBLE}
            const nodes=document.querySelectorAll({selector});
            if(nodes.length!==1) return {{error:'Selector is no longer unique'}};
            const el=nodes[0];
            if(!visible(el) || el.matches(':disabled,[aria-disabled=true]')) return {{error:'Element is not enabled and visible'}};
            const link=el.closest('a[href],area[href]');
            if(link && link.protocol!=='javascript:' && (link.origin!==location.origin || link.hasAttribute('download') || (link.target && !['_self','_top','_parent'].includes(link.target)))) return {{error:'Link would leave the permitted page or initiate a download'}};
            const form=el.form || el.closest('form');
            if(form && new URL(el.getAttribute('formaction')||form.action,location.href).origin!==location.origin) return {{error:'Form would submit outside the permitted origin'}};
            el.scrollIntoView({{block:'center',inline:'center',behavior:'instant'}});
            const rect=el.getBoundingClientRect(), x=Math.max(0,rect.left)+(Math.min(innerWidth,rect.right)-Math.max(0,rect.left))/2, y=Math.max(0,rect.top)+(Math.min(innerHeight,rect.bottom)-Math.max(0,rect.top))/2;
            const hit=document.elementFromPoint(x,y);
            if(!hit || (hit!==el && !el.contains(hit))) return {{error:'Element is covered or cannot receive pointer input'}};
            return {{x,y}};
        }})()"#
        );
        let point = self.evaluate(script).await?;
        if let Some(error) = point["error"].as_str() {
            bail!("{error}");
        }
        let x = point["x"]
            .as_f64()
            .context("element has no pointer position")?;
        let y = point["y"]
            .as_f64()
            .context("element has no pointer position")?;
        self.command(
            "Input.dispatchMouseEvent",
            json!({"type":"mousePressed","x":x,"y":y,"button":"left","clickCount":1}),
            true,
        )
        .await?;
        self.command(
            "Input.dispatchMouseEvent",
            json!({"type":"mouseReleased","x":x,"y":y,"button":"left","clickCount":1}),
            true,
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        Ok(())
    }

    pub async fn fill(&mut self, selector: &str, text: &str) -> Result<()> {
        self.wait_for(Some(selector), None).await?;
        let selector = json!(selector).to_string();
        let script = format!(
            r#"(() => {{
            {VISIBLE}
            const nodes=document.querySelectorAll({selector});
            if(nodes.length!==1) return {{error:'Selector is no longer unique'}};
            const el=nodes[0];
            if(!visible(el) || el.disabled || el.readOnly || el.matches('[aria-disabled=true],[aria-readonly=true]')) return {{error:'Element is not editable and visible'}};
            if(!(el.tagName==='TEXTAREA' || (el.tagName==='INPUT' && ['text','search','email','tel','url'].includes(el.type)) || el.isContentEditable)) return {{error:'Element is not a supported text field'}};
            el.scrollIntoView({{block:'center',behavior:'instant'}}); el.focus();
            if (el.isContentEditable) {{ const range=document.createRange(); range.selectNodeContents(el); const selection=getSelection(); selection.removeAllRanges(); selection.addRange(range); }}
            else if (typeof el.select==='function') {{ el.select(); }}
            return {{focused:document.activeElement===el}};
        }})()"#
        );
        let result = self.evaluate(script).await?;
        if let Some(error) = result["error"].as_str() {
            bail!("{error}");
        }
        if result["focused"] != true {
            bail!("could not focus the text field");
        }
        if text.is_empty() {
            self.command("Input.dispatchKeyEvent", json!({"type":"keyDown","key":"Backspace","code":"Backspace","windowsVirtualKeyCode":8}), true).await?;
            self.command("Input.dispatchKeyEvent", json!({"type":"keyUp","key":"Backspace","code":"Backspace","windowsVirtualKeyCode":8}), true).await?;
        } else {
            self.command("Input.insertText", json!({"text":text}), true)
                .await?;
        }
        let expected = json!(text).to_string();
        let script = format!("(() => {{const el=document.querySelector({selector}); return !!el && (el.isContentEditable?el.innerText:el.value)==={expected};}})()");
        if self.evaluate(script).await? != true {
            bail!("text field did not retain the requested input");
        }
        Ok(())
    }

    pub async fn screenshot(&mut self) -> Result<String> {
        let screenshot = self
            .command(
                "Page.captureScreenshot",
                json!({"format":"png","fromSurface":true,"captureBeyondViewport":false}),
                true,
            )
            .await?;
        Ok(screenshot["data"]
            .as_str()
            .context("DevTools did not return screenshot data")?
            .to_string())
    }

    pub async fn ensure_screenshot_origin(&mut self, target: &Target) -> Result<()> {
        let tree = self.command("Page.getFrameTree", json!({}), true).await?;
        let url = tree["frameTree"]["frame"]["url"]
            .as_str()
            .context("page screenshot origin is unavailable")?;
        if url == "about:blank"
            || url.starts_with("chrome-error://chromewebdata/")
            || Url::parse(url).is_ok_and(|url| target.allows(&url))
        {
            Ok(())
        } else {
            bail!("page is outside the permitted screenshot origin")
        }
    }

    pub async fn close(&mut self) {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.command("Browser.close", json!({}), false),
        )
        .await;
        if !matches!(
            tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await,
            Ok(Ok(_))
        ) {
            stop_child(&mut self.child).await;
        }
    }
}

struct StartupDiagnostics {
    tail: Arc<Mutex<Vec<u8>>>,
    task: JoinHandle<()>,
}

impl StartupDiagnostics {
    fn capture(child: &mut Child) -> Result<Self> {
        let mut stderr = child
            .stderr
            .take()
            .context("browser startup diagnostics unavailable")?;
        let tail = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&tail);
        let task = tokio::spawn(async move {
            const MAX_BYTES: usize = 8192;
            let mut chunk = [0; 1024];
            while let Ok(count) = stderr.read(&mut chunk).await {
                if count == 0 {
                    break;
                }
                if let Ok(mut tail) = capture.lock() {
                    let overflow = (tail.len() + count).saturating_sub(MAX_BYTES);
                    if overflow > 0 {
                        tail.drain(..overflow);
                    }
                    tail.extend_from_slice(&chunk[..count]);
                }
            }
        });
        Ok(Self { tail, task })
    }

    fn text(&self) -> String {
        self.tail
            .lock()
            .map(|tail| String::from_utf8_lossy(&tail).into_owned())
            .unwrap_or_default()
    }

    fn refusal(&self) -> Option<&'static str> {
        let text = self.text();
        if text.contains("DevTools remote debugging is disallowed by the system admin") {
            return Some("DevTools remote debugging is disallowed by the system admin");
        }
        if text.contains("DevTools remote debugging requires a non-default data directory") {
            return Some("browser could not confirm the disposable data directory differs from its default directory");
        }
        None
    }

    fn error(&self, profile: &Path, reason: &str) -> anyhow::Error {
        let text = self
            .text()
            .replace(&profile.display().to_string(), "<browser-profile>");
        let mut lines: Vec<_> = text
            .lines()
            .filter(|line| {
                line.contains("FATAL")
                    || line.contains("ERROR")
                    || line.contains("Check failed")
                    || line.contains("DevTools remote debugging")
            })
            .rev()
            .take(5)
            .collect();
        lines.reverse();
        let detail: String = lines.join(" | ").chars().take(1800).collect();
        if detail.is_empty() {
            anyhow!(reason.to_owned())
        } else {
            anyhow!("{reason}: {detail}")
        }
    }
}

impl Drop for StartupDiagnostics {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn stop_child(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
    }
}

const VISIBLE: &str = r#"const visible = el => {
    if (!el || !el.getClientRects().length) return false;
    const rect=el.getBoundingClientRect();
    if (rect.width<=0 || rect.height<=0) return false;
    for(let current=el; current; current=current.parentElement) {
        const style=getComputedStyle(current);
        if(style.visibility==='hidden' || style.visibility==='collapse' || style.display==='none' || Number(style.opacity)===0) return false;
    }
    return true;
};"#;

// Applied before ordinary page scripts in every document. WebRTC can open
// peer transports outside ordinary HTTP proxying, so remove its constructors
// in addition to Chromium's non-proxied UDP policy.
const DOCUMENT_RESTRICTIONS: &str = r#"(() => {
    for (const name of ['RTCPeerConnection','webkitRTCPeerConnection']) {
        Object.defineProperty(globalThis,name,{value:undefined,writable:false,configurable:false});
    }
    document.addEventListener('click', event => {
        const link=event.target?.closest?.('a[href],area[href]');
        if(link && link.protocol!=='javascript:' && (link.origin!==location.origin || link.hasAttribute('download') || (link.target && !['_self','_top','_parent'].includes(link.target)))) {
            event.preventDefault(); event.stopImmediatePropagation();
        }
    },true);
    document.addEventListener('submit', event => {
        const form=event.target, submitter=event.submitter;
        if(new URL(submitter?.getAttribute('formaction')||form.action,location.href).origin!==location.origin) {
            event.preventDefault(); event.stopImmediatePropagation();
        }
    },true);
    globalThis.navigation?.addEventListener('navigate',event => {
        const url=new URL(event.destination.url);
        if(url.origin!==location.origin || event.downloadRequest!=null) event.preventDefault();
    });
})();"#;

#[cfg(test)]
pub(super) fn browser_executable() -> Option<PathBuf> {
    browser_executables().into_iter().next()
}

fn browser_executables() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    #[cfg(windows)]
    for root in [
        "ProgramW6432",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "LOCALAPPDATA",
    ] {
        if let Some(root) = std::env::var_os(root) {
            let root = PathBuf::from(root);
            candidates.push(root.join("Google/Chrome/Application/chrome.exe"));
            candidates.push(root.join("Microsoft/Edge/Application/msedge.exe"));
        }
    }
    #[cfg(target_os = "macos")]
    candidates.extend(
        [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ]
        .map(PathBuf::from),
    );
    #[cfg(all(unix, not(target_os = "macos")))]
    candidates.extend(
        [
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/usr/bin/microsoft-edge",
        ]
        .map(PathBuf::from),
    );
    let mut existing = Vec::new();
    for path in candidates.into_iter().filter(|path| path.is_file()) {
        if let Ok(path) = path.canonicalize() {
            if !existing.contains(&path) {
                existing.push(path);
            }
        }
    }
    existing
}

async fn devtools_endpoint(
    profile: &Path,
    child: &mut Child,
    diagnostics: &StartupDiagnostics,
) -> Result<String> {
    let started = Instant::now();
    loop {
        if let Some(reason) = diagnostics.refusal() {
            bail!("{reason}");
        }
        if let Some(status) = child.try_wait()? {
            bail!("browser quit during startup ({status})");
        }
        if let Ok(content) = tokio::fs::read_to_string(profile.join("DevToolsActivePort")).await {
            let mut lines = content.lines();
            if let (Some(port), Some(path)) = (lines.next(), lines.next()) {
                if let Ok(port) = port.parse::<u16>() {
                    if port != 0
                        && path.starts_with("/devtools/browser/")
                        && path["/devtools/browser/".len()..].parse::<Uuid>().is_ok()
                    {
                        return Ok(format!("ws://127.0.0.1:{port}{path}"));
                    }
                }
            }
        }
        if started.elapsed() > Duration::from_secs(14) {
            bail!("browser did not publish a DevTools endpoint");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
