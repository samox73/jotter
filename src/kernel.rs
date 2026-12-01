//! Kernel lifecycle + wire protocol. The UI owns a `Kernel` handle and an
//! `mpsc::Receiver<Event>`; small tokio tasks pump the sockets.

use std::{collections::HashMap, path::PathBuf};

use anyhow::{Context, Result, anyhow};
use jupyter_protocol::{
    ConnectionInfo, Transport,
    messaging::{
        CompleteRequest, ExecuteRequest, ExecutionState, InputReply, InspectRequest,
        InterruptRequest, JupyterMessage, JupyterMessageContent, KernelInfoRequest, ReplyStatus,
    },
};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;

/// Kernel-side happenings, applied to app state in the main loop.
pub enum Event {
    /// Background launch finished.
    Ready(Box<Kernel>),
    /// Background launch `launch` failed (reason for the status line).
    LaunchFailed { launch: u64, reason: String },
    /// Launch `launch` found no kernelspec named `wanted`; `kernels` are the
    /// installed ones as (name, language), for the user to pick from.
    NotFound { launch: u64, wanted: String, kernels: Vec<(String, String)> },
    /// `Kernel::list` finished: the installed kernels as (name, language),
    /// and the name `:kernel` was given, if any.
    Kernels { wanted: Option<String>, kernels: Vec<(String, String)> },
    /// A launch looked the kernelspecs up: the installed kernels' names
    /// (`:kernel` completion).
    Installed(Vec<String>),
    /// nbformat-shaped output object for the cell that sent `parent`.
    Output { parent: String, output: Value },
    /// `execute_input` arrived: the kernel assigned an execution count.
    ExecutionCount { parent: String, count: i64 },
    /// update_display_data: replace every output carrying this display_id.
    UpdateDisplay { display_id: String, output: Value },
    /// complete_reply: `matches` replace the code from char `start` to the
    /// request's cursor;
    /// `types` maps a match to its (kind, signature) where IPython said
    /// (`_jupyter_types_experimental`; jedi fills signatures, the live
    /// completer only kinds).
    Complete {
        parent: String,
        matches: Vec<String>,
        start: usize,
        types: HashMap<String, (String, String)>,
    },
    /// inspect_reply: `text` is the text/plain doc (may carry ANSI colors).
    Inspect { parent: String, text: Option<String> },
    /// clear_output arrived; with `wait` the clear is deferred to next output.
    Clear { parent: String, wait: bool },
    /// The kernel asked for user input (`input()`); reply via `Kernel::reply_input`.
    Input { request: Box<JupyterMessage>, prompt: String, password: bool },
    /// iopub status: kernel busy/idle while handling request `parent`.
    Status { parent: String, busy: bool },
    /// execute_reply arrived (the execution ends once its idle status is in too).
    Done { parent: String },
    /// The kernel process exited on its own (reason includes last stderr line).
    Dead(String),
    /// `language_info` of the kernel's kernel_info_reply, as notebooks store it.
    LanguageInfo(Value),
    /// Human-readable status (launch errors, ...).
    Info(String),
}

pub struct Kernel {
    /// Kernelspec name.
    pub name: String,
    /// Directory the kernelspec was found in — disambiguates venv vs global.
    pub spec_dir: PathBuf,
    /// kernelspec display name and language (notebook metadata, highlighting).
    pub display_name: String,
    pub language: String,
    /// Which `App::spawn_kernel` call produced this kernel (stale-launch guard).
    pub launch: u64,
    session: String,
    shell_tx: mpsc::UnboundedSender<JupyterMessage>,
    control_tx: mpsc::UnboundedSender<JupyterMessage>,
    stdin_tx: mpsc::UnboundedSender<JupyterMessage>,
    pid: Option<u32>,
    /// Tells the monitor task to kill the child (fired on Drop).
    kill_tx: Option<tokio::sync::oneshot::Sender<()>>,
    /// kernelspec interrupt_mode == "message"; otherwise SIGINT the process.
    interrupt_via_message: bool,
    connection_file: PathBuf,
    /// The iopub and shell-reply pumps: they would outlive the kernel, their
    /// sockets reconnecting to its ports forever (stopped on Drop).
    pumps: [tokio::task::AbortHandle; 2],
}

/// `share/jupyter` of every `.venv`/`venv` from the notebook's directory
/// upwards, nearest first (existing or not).
fn project_venv_dirs(notebook_dir: &std::path::Path) -> impl Iterator<Item = PathBuf> + '_ {
    notebook_dir
        .ancestors()
        .flat_map(|dir| [".venv", "venv"].iter().map(move |v| dir.join(v).join("share/jupyter")))
}

/// Every installed kernelspec, best first; a name resolves to its first
/// entry. Activated env ($VIRTUAL_ENV: uv/poetry/pdm/venv; $CONDA_PREFIX:
/// conda/mamba/pixi), then .venv/venv next to the notebook or in the nearest
/// parent directory (project root above a notebooks/ subdir), then the global
/// dirs (JUPYTER_PATH, standard paths, `jupyter --paths` when available).
async fn kernelspecs(notebook_dir: &std::path::Path) -> Vec<jupyter_zmq_client::KernelspecDir> {
    let venv_dirs = ["VIRTUAL_ENV", "CONDA_PREFIX"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|p| PathBuf::from(p).join("share/jupyter"))
        .chain(project_venv_dirs(notebook_dir))
        .filter(|d| d.is_dir());
    let mut all = Vec::new();
    for dir in venv_dirs {
        for mut spec in jupyter_zmq_client::read_kernelspec_jsons(&dir).await {
            // ipykernel ships argv[0] = "python" (relative); jupyter clients
            // substitute their own interpreter. Ours is the venv's python.
            if let Some(arg0) = spec.kernelspec.argv.first_mut()
                && !arg0.contains('/')
                && arg0.starts_with("python")
                && let Some(venv) = dir.parent().and_then(|p| p.parent())
            {
                *arg0 = venv.join("bin/python").to_string_lossy().into_owned();
            }
            all.push(spec);
        }
    }
    all.extend(jupyter_zmq_client::list_kernelspecs_with_jupyter_paths().await);
    all
}

/// The kernels in `specs` as (name, language), each name once.
fn names(specs: &[jupyter_zmq_client::KernelspecDir]) -> Vec<(String, String)> {
    let mut kernels: Vec<(String, String)> = Vec::new();
    for s in specs {
        if !kernels.iter().any(|(n, _)| *n == s.kernel_name) {
            kernels.push((s.kernel_name.clone(), s.kernelspec.language.clone()));
        }
    }
    kernels
}

/// Start the kernel process. Its stderr is drained and its exit watched:
/// dying on its own is reported as `Event::Dead`, the returned sender kills it.
fn spawn_process(
    spec: jupyter_zmq_client::KernelspecDir,
    connection_file: &std::path::Path,
    notebook_dir: &std::path::Path,
    tx: &mpsc::UnboundedSender<Event>,
) -> Result<(Option<u32>, tokio::sync::oneshot::Sender<()>)> {
    let mut cmd = spec
        .command(connection_file, Some(std::process::Stdio::piped()), None)
        .map_err(|e| anyhow!("kernel argv: {e}"))?;
    cmd.current_dir(notebook_dir);
    // Orphan protection for exits that skip Drop (signals, panics, the
    // runtime tearing down the monitor task): ipykernel's parent poller
    // exits once its parent is gone — what jupyter_client sets too.
    cmd.env("JPY_PARENT_PID", std::process::id().to_string());
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn().context("spawning kernel process")?;
    let pid = child.id();
    log::info!("kernel spawned, pid {pid:?}, connection file {}", connection_file.display());

    // Keep the last stderr line: it's the diagnosis when the kernel dies
    // (and the pipe must be drained anyway or the kernel could block).
    let last_stderr = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    if let Some(stderr) = child.stderr.take() {
        let last = last_stderr.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if !line.trim().is_empty() {
                    log::info!("kernel stderr: {line}");
                    *last.lock().unwrap() = line;
                }
            }
        });
    }

    // Monitor: report unexpected exit; kill on demand (Kernel::drop).
    let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel::<()>();
    let monitor_tx = tx.clone();
    tokio::spawn(async move {
        let status = tokio::select! {
            status = child.wait() => Some(status),
            _ = &mut kill_rx => None,
        };
        match status {
            Some(status) => {
                let code = status.map_or_else(|e| e.to_string(), |s| s.to_string());
                let stderr = last_stderr.lock().unwrap().clone();
                log::warn!("kernel died ({code}): {stderr}");
                let _ = monitor_tx.send(Event::Dead(format!("kernel died ({code}): {stderr}")));
            }
            None => {
                let _ = child.start_kill();
                let _ = child.wait().await;
            }
        }
    });
    Ok((pid, kill_tx))
}

fn pump_iopub(
    mut iopub: jupyter_zmq_client::ClientIoPubConnection,
    tx: &mpsc::UnboundedSender<Event>,
) -> tokio::task::AbortHandle {
    // iopub pump: kernel outputs/status -> UI events
    let iopub_tx = tx.clone();
    let iopub_pump = tokio::spawn(async move {
        loop {
            match iopub.read().await {
                Ok(msg) => {
                    if let Some(ev) = translate_iopub(msg)
                        && iopub_tx.send(ev).is_err()
                    {
                        break; // UI gone
                    }
                }
                Err(e) => {
                    log::warn!("iopub read failed: {e}");
                    let _ = iopub_tx.send(Event::Info(format!("kernel connection lost: {e}")));
                    break;
                }
            }
        }
    });
    iopub_pump.abort_handle()
}

/// The sender for shell requests, and the reply pump's handle.
fn pump_shell(
    shell: jupyter_zmq_client::ClientShellConnection,
    tx: &mpsc::UnboundedSender<Event>,
) -> (mpsc::UnboundedSender<JupyterMessage>, tokio::task::AbortHandle) {
    // shell: sender task + reply pump. One request in flight at a time:
    // ipykernel 7.0-7.3 can strand a request that arrives while it sends a
    // reply (edge-triggered ZMQ_FD, ipython/ipykernel#1529, fixed in 7.4),
    // leaving the kernel idle with our request unread. Kept although 7.4
    // is out: projects pin older ipykernels, and kernel_info reports
    // IPython's version, not ipykernel's, so a fixed kernel can't be told
    // apart. The kernel runs shell requests one by one anyway, so waiting
    // for each reply costs nothing.
    let (mut shell_send, mut shell_recv) = shell.split();
    let (shell_tx, mut shell_rx) = mpsc::unbounded_channel::<JupyterMessage>();
    // (parent, the reply was a failed execute); no parent: a reply that
    // couldn't be decoded, which can only be the in-flight request's
    let (replied_tx, mut replied_rx) = mpsc::unbounded_channel::<(Option<String>, bool)>();
    let abort_tx = tx.clone();
    tokio::spawn(async move {
        let mut kept = std::collections::VecDeque::new();
        // request types this kernel has left unanswered (evcxr: inspect),
        // with the request given up on: not sent again, or each would
        // hold up the runs behind it. A reply that comes after all (Julia
        // compiles its first inspect for longer than the wait) lifts that.
        let mut unanswered: Vec<(String, String)> = Vec::new();
        loop {
            let msg = match kept.pop_front() {
                Some(msg) => msg,
                None => match shell_rx.recv().await {
                    Some(msg) => msg,
                    None => break,
                },
            };
            let id = msg.header.msg_id.clone();
            let kind = msg.header.msg_type.clone();
            let stops = stops_on_error(&msg);
            // a run takes as long as it takes, and every kernel answers
            // kernel_info, if only once it is up
            let patient = matches!(
                msg.content,
                JupyterMessageContent::ExecuteRequest(_)
                    | JupyterMessageContent::KernelInfoRequest(_)
            );
            while let Ok((late, _)) = replied_rx.try_recv() {
                unanswered.retain(|(_, given_up)| Some(given_up) != late.as_ref());
            }
            if unanswered.iter().any(|(k, _)| *k == kind) {
                let _ = abort_tx.send(no_reply(&kind, id));
                continue;
            }
            if shell_send.send(msg).await.is_err() {
                break;
            }
            let reply = async {
                loop {
                    match replied_rx.recv().await {
                        Some((Some(parent), failed)) if parent == id => break Some(failed),
                        Some((None, _)) => {
                            let _ = abort_tx.send(no_reply(&kind, id.clone()));
                            break Some(true);
                        }
                        // a late reply to a request given up on
                        Some((late, _)) => {
                            unanswered.retain(|(_, given_up)| Some(given_up) != late.as_ref())
                        }
                        None => break None,
                    }
                }
            };
            // anything else is answered promptly or (by some kernels) never
            let reply = if patient {
                reply.await
            } else {
                match tokio::time::timeout(REPLY_WAIT, reply).await {
                    Ok(reply) => reply,
                    Err(_) => {
                        log::warn!(
                            "no reply to {kind} in {REPLY_WAIT:?}: not asking again until it comes"
                        );
                        let _ = abort_tx.send(no_reply(&kind, id.clone()));
                        unanswered.push((kind, id));
                        Some(false)
                    }
                }
            };
            let Some(failed) = reply else {
                return; // reply pump gone: connection lost
            };
            // stop_on_error: the kernel only aborts runs it has queued,
            // which is none now, so skip the ones queued here instead,
            // ending each as an aborted run ends (reply, then idle)
            if stops && failed {
                while let Ok(next) = shell_rx.try_recv() {
                    if stops_on_error(&next) {
                        let parent = next.header.msg_id;
                        let _ = abort_tx.send(Event::Done { parent: parent.clone() });
                        let _ = abort_tx.send(Event::Status { parent, busy: false });
                    } else {
                        kept.push_back(next);
                    }
                }
            }
        }
    });
    let reply_tx = tx.clone();
    let reply_pump = tokio::spawn(async move {
        use jupyter_zmq_client::RuntimeError;
        loop {
            let msg = match shell_recv.read().await {
                Ok(msg) => msg,
                Err(e @ (RuntimeError::ZmqError(_) | RuntimeError::IoError(_))) => {
                    log::warn!("shell read failed: {e}");
                    let _ = reply_tx.send(Event::Info(format!("kernel connection lost: {e}")));
                    break;
                }
                // a reply this client can't decode (IRkernel answers an
                // interrupted run with status "abort"): the request is
                // over all the same
                Err(e) => {
                    log::warn!("undecodable shell reply: {e}");
                    let _ = replied_tx.send((None, true));
                    continue;
                }
            };
            let parent = parent_id(&msg);
            let failed = matches!(
                &msg.content,
                JupyterMessageContent::ExecuteReply(x) if x.status != ReplyStatus::Ok
            );
            let _ = replied_tx.send((Some(parent.clone()), failed)); // next request may go
            let event = match msg.content {
                JupyterMessageContent::ExecuteReply(_) => Event::Done { parent },
                JupyterMessageContent::CompleteReply(x) => Event::Complete {
                    parent,
                    types: completion_types(&x.metadata),
                    matches: x.matches,
                    start: x.cursor_start,
                },
                JupyterMessageContent::InspectReply(x) => Event::Inspect {
                    parent,
                    text: x
                        .found
                        .then(|| serde_json::to_value(&x.data).ok())
                        .flatten()
                        .and_then(|d| d.get("text/plain")?.as_str().map(plain)),
                },
                JupyterMessageContent::KernelInfoReply(x) => {
                    match serde_json::to_value(&x.language_info) {
                        Ok(info) => Event::LanguageInfo(info),
                        Err(_) => continue,
                    }
                }
                _ => continue,
            };
            if reply_tx.send(event).is_err() {
                break;
            }
        }
    });
    (shell_tx, reply_pump.abort_handle())
}

fn pump_stdin(
    stdin: jupyter_zmq_client::ClientStdinConnection,
    tx: &mpsc::UnboundedSender<Event>,
) -> mpsc::UnboundedSender<JupyterMessage> {
    // stdin: input_request -> UI event; input_reply queued back from the UI
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<JupyterMessage>();
    let (mut stdin_send, mut stdin_recv) = stdin.split();
    let input_tx = tx.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                msg = stdin_recv.read() => {
                    let Ok(msg) = msg else { break };
                    if let JupyterMessageContent::InputRequest(x) = &msg.content {
                        let (prompt, password) = (x.prompt.clone(), x.password);
                        if input_tx
                            .send(Event::Input { request: Box::new(msg), prompt, password })
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                reply = stdin_rx.recv() => match reply {
                    Some(msg) => {
                        if stdin_send.send(msg).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
    });
    stdin_tx
}

fn pump_control(
    control: jupyter_zmq_client::ClientControlConnection,
) -> mpsc::UnboundedSender<JupyterMessage> {
    // control: sender task (replies are not interesting yet; the recv half
    // must stay alive or the socket closes, so the task holds both)
    let (control_tx, mut control_rx) = mpsc::unbounded_channel::<JupyterMessage>();
    let (mut control_send, control_recv) = control.split();
    tokio::spawn(async move {
        let _keep_alive = control_recv;
        while let Some(msg) = control_rx.recv().await {
            if control_send.send(msg).await.is_err() {
                break;
            }
        }
    });
    control_tx
}

impl Kernel {
    /// `:kernel [wanted]`: every installed kernel, reported as `Event::Kernels`.
    pub async fn list(
        wanted: Option<String>,
        notebook_dir: PathBuf,
        tx: mpsc::UnboundedSender<Event>,
    ) {
        let notebook_dir = notebook_dir.canonicalize().unwrap_or(notebook_dir);
        let kernels = names(&kernelspecs(&notebook_dir).await);
        let _ = tx.send(Event::Kernels { wanted, kernels });
    }

    /// Resolve + launch a kernel and wire all channels. Run in the background;
    /// reports back as `Event::Ready` / `NotFound` / `LaunchFailed` on `tx`.
    pub async fn launch(
        name: String,
        notebook_dir: PathBuf,
        tx: mpsc::UnboundedSender<Event>,
        launch: u64,
    ) {
        // Absolute notebook dir: venv-relative argv stays valid, and the kernel
        // runs with cwd = notebook dir so relative paths in cells resolve like
        // they do in jupyterlab.
        let notebook_dir = notebook_dir.canonicalize().unwrap_or(notebook_dir);
        let mut specs = kernelspecs(&notebook_dir).await;
        let kernels = names(&specs);
        let _ = tx.send(Event::Installed(kernels.iter().map(|(n, _)| n.clone()).collect()));
        let Some(at) = specs.iter().position(|s| s.kernel_name == name) else {
            // no silent fallback to some other kernel: the user picks
            let _ = tx.send(Event::NotFound { launch, wanted: name, kernels });
            return;
        };
        match Self::launch_inner(specs.swap_remove(at), &name, &notebook_dir, tx.clone()).await {
            Ok(mut kernel) => {
                kernel.launch = launch;
                let _ = tx.send(Event::Ready(Box::new(kernel)));
            }
            Err(e) => {
                let reason = format!("kernel '{name}' failed: {e:#}");
                let _ = tx.send(Event::LaunchFailed { launch, reason });
            }
        }
    }

    async fn launch_inner(
        spec: jupyter_zmq_client::KernelspecDir,
        name: &str,
        notebook_dir: &std::path::Path,
        tx: mpsc::UnboundedSender<Event>,
    ) -> Result<Kernel> {
        let resolved_name = spec.kernel_name.clone();
        let spec_dir = spec.path.clone();
        let display_name = spec.kernelspec.display_name.clone();
        let language = spec.kernelspec.language.clone();
        log::info!(
            "kernelspec '{resolved_name}' from {}, argv {:?}",
            spec_dir.display(),
            spec.kernelspec.argv
        );
        let interrupt_via_message = spec.kernelspec.interrupt_mode.as_deref() == Some("message");

        let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let ports =
            jupyter_zmq_client::peek_ports(ip, 5).await.map_err(|e| anyhow!("free ports: {e}"))?;
        let session = uuid::Uuid::new_v4().to_string();
        let info = ConnectionInfo {
            ip: "127.0.0.1".into(),
            transport: Transport::TCP,
            shell_port: ports[0],
            iopub_port: ports[1],
            stdin_port: ports[2],
            control_port: ports[3],
            hb_port: ports[4],
            key: uuid::Uuid::new_v4().to_string(),
            signature_scheme: "hmac-sha256".into(),
            kernel_name: Some(name.into()),
        };

        let dir = jupyter_zmq_client::runtime_dir();
        tokio::fs::create_dir_all(&dir).await.ok();
        let connection_file = dir.join(format!("jotter-{session}.json"));
        tokio::fs::write(&connection_file, serde_json::to_string(&info)?)
            .await
            .with_context(|| format!("writing {}", connection_file.display()))?;

        let (pid, kill_tx) = spawn_process(spec, &connection_file, notebook_dir, &tx)?;

        let iopub = jupyter_zmq_client::create_client_iopub_connection(&info, "", &session)
            .await
            .map_err(|e| anyhow!("iopub connect: {e}"))?;
        let identity =
            jupyter_zmq_client::peer_identity_for_session(&session).map_err(|e| anyhow!("{e}"))?;
        let shell = jupyter_zmq_client::create_client_shell_connection_with_identity(
            &info,
            &session,
            identity.clone(),
        )
        .await
        .map_err(|e| anyhow!("shell connect: {e}"))?;
        // stdin must share the shell's identity so input_request routes to us
        let stdin = jupyter_zmq_client::create_client_stdin_connection_with_identity(
            &info, &session, identity,
        )
        .await
        .map_err(|e| anyhow!("stdin connect: {e}"))?;
        let control = jupyter_zmq_client::create_client_control_connection(&info, &session)
            .await
            .map_err(|e| anyhow!("control connect: {e}"))?;

        let iopub_pump = pump_iopub(iopub, &tx);
        let (shell_tx, reply_pump) = pump_shell(shell, &tx);
        let stdin_tx = pump_stdin(stdin, &tx);
        let control_tx = pump_control(control);

        // what language this is, for the notebook's metadata
        let _ =
            shell_tx.send(JupyterMessage::new(KernelInfoRequest {}, None).with_session(&session));

        Ok(Kernel {
            name: resolved_name,
            spec_dir,
            display_name,
            language,
            launch: 0,
            session,
            shell_tx,
            control_tx,
            stdin_tx,
            pid,
            kill_tx: Some(kill_tx),
            interrupt_via_message,
            connection_file,
            pumps: [iopub_pump, reply_pump],
        })
    }

    /// Queue an execute_request; returns its msg_id for routing outputs.
    pub fn execute(&self, code: String) -> String {
        let msg = JupyterMessage::new(
            ExecuteRequest {
                code,
                silent: false,
                store_history: true,
                user_expressions: None,
                allow_stdin: true,
                stop_on_error: true,
            },
            None,
        );
        self.shell(msg)
    }

    /// Run `code` silently (no outputs recorded, no history, no count):
    /// kernel setup like switching the completer.
    pub fn execute_silent(&self, code: &str) {
        let msg = JupyterMessage::new(
            ExecuteRequest {
                code: code.into(),
                silent: true,
                store_history: false,
                user_expressions: None,
                allow_stdin: false,
                stop_on_error: false,
            },
            None,
        );
        self.shell(msg);
    }

    /// Queue a complete_request; `cursor_pos` counts unicode code points.
    pub fn complete(&self, code: String, cursor_pos: usize) -> String {
        self.shell(JupyterMessage::new(CompleteRequest { code, cursor_pos }, None))
    }

    /// Queue an inspect_request (Shift+Tab docs) at `cursor_pos`.
    pub fn inspect(&self, code: String, cursor_pos: usize) -> String {
        let req = InspectRequest { code, cursor_pos, detail_level: Some(0) };
        self.shell(JupyterMessage::new(req, None))
    }

    /// Send on shell under our session; returns the msg_id replies carry.
    fn shell(&self, msg: JupyterMessage) -> String {
        let msg = msg.with_session(&self.session);
        let id = msg.header.msg_id.clone();
        let _ = self.shell_tx.send(msg);
        id
    }

    /// Answer an `input_request` (must be a child of the request message).
    pub fn reply_input(&self, request: &JupyterMessage, value: String) {
        let reply = JupyterMessage::new(InputReply { value, ..Default::default() }, Some(request))
            .with_session(&self.session);
        let _ = self.stdin_tx.send(reply);
    }

    pub fn interrupt(&self) {
        if self.interrupt_via_message {
            let msg = JupyterMessage::new(InterruptRequest {}, None).with_session(&self.session);
            let _ = self.control_tx.send(msg);
        } else if let Some(pid) = self.pid {
            // jupyter-client behavior for interrupt_mode=signal (ipykernel default)
            unsafe { libc::kill(pid as i32, libc::SIGINT) };
        }
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        if let Some(kill) = self.kill_tx.take() {
            let _ = kill.send(()); // monitor task kills + reaps the child
        }
        let _ = std::fs::remove_file(&self.connection_file);
        for pump in &self.pumps {
            pump.abort();
        }
    }
}

/// Docs text without overstrike: R's help underlines and emboldens the way
/// man pages do, as `_\x08H` and `H\x08H`.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\x08' {
            out.pop();
        } else {
            out.push(c);
        }
    }
    out
}

/// `_jupyter_types_experimental` of a complete_reply: text -> (type, signature).
fn completion_types(meta: &serde_json::Map<String, Value>) -> HashMap<String, (String, String)> {
    let str_of = |e: &Value, k: &str| e.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    meta.get("_jupyter_types_experimental")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|e| (str_of(e, "text"), (str_of(e, "type"), str_of(e, "signature"))))
        .collect()
}

/// A run that should skip the runs queued behind it when it fails.
fn stops_on_error(msg: &JupyterMessage) -> bool {
    matches!(&msg.content, JupyterMessageContent::ExecuteRequest(x) if x.stop_on_error)
}

/// How long a complete/inspect request may hold up the requests behind it.
const REPLY_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// What the UI gets for request `parent` of type `kind` when no usable reply
/// came: the same as an empty one.
fn no_reply(kind: &str, parent: String) -> Event {
    match kind {
        "complete_request" => {
            Event::Complete { parent, matches: Vec::new(), start: 0, types: HashMap::new() }
        }
        "inspect_request" => Event::Inspect { parent, text: None },
        _ => Event::Done { parent },
    }
}

fn parent_id(msg: &JupyterMessage) -> String {
    msg.parent_header.as_ref().map(|h| h.msg_id.clone()).unwrap_or_default()
}

fn translate_iopub(msg: JupyterMessage) -> Option<Event> {
    let parent = parent_id(&msg);
    use JupyterMessageContent as C;
    match msg.content {
        C::StreamContent(x) => nb_output(parent, "stream", x),
        C::ExecuteResult(x) => nb_output(parent, "execute_result", x),
        C::DisplayData(x) => nb_output(parent, "display_data", x),
        C::UpdateDisplayData(x) => {
            let display_id = x.transient.display_id.clone()?;
            match nb_output(parent, "display_data", x)? {
                Event::Output { output, .. } => Some(Event::UpdateDisplay { display_id, output }),
                _ => None,
            }
        }
        C::ErrorOutput(x) => nb_output(parent, "error", x),
        C::ClearOutput(x) => Some(Event::Clear { parent, wait: x.wait }),
        C::ExecuteInput(x) => {
            let count = serde_json::to_value(x.execution_count).ok()?.as_i64()?;
            Some(Event::ExecutionCount { parent, count })
        }
        C::Status(x) => {
            Some(Event::Status { parent, busy: matches!(x.execution_state, ExecutionState::Busy) })
        }
        _ => None,
    }
}

/// Serialize a protocol content struct and stamp the nbformat output_type.
fn nb_output<T: Serialize>(parent: String, ty: &str, x: T) -> Option<Event> {
    // `transient` (display_id) stays for update_display_data routing;
    // Notebook::save strips it
    let mut output = serde_json::to_value(x).ok()?;
    output["output_type"] = ty.into();
    Some(Event::Output { parent, output })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_venv_dirs_walk_up_nearest_first() {
        let dirs: Vec<_> = project_venv_dirs(std::path::Path::new("/repo/notebooks")).collect();
        let want = [
            "/repo/notebooks/.venv/share/jupyter",
            "/repo/notebooks/venv/share/jupyter",
            "/repo/.venv/share/jupyter",
            "/repo/venv/share/jupyter",
            "/.venv/share/jupyter",
            "/venv/share/jupyter",
        ];
        assert_eq!(dirs, want.map(PathBuf::from));
    }

    #[test]
    fn docs_lose_their_overstrike() {
        assert_eq!(plain("_\x08P_\x08r_\x08i_\x08n_\x08t V\x08Va\x08al\x08l: ok"), "Print Val: ok");
    }

    /// End-to-end against a real python kernel. Ignored by default because it
    /// needs ipykernel installed; run with `cargo test -- --ignored`.
    #[tokio::test]
    #[ignore = "spawns a real python kernel (needs ipykernel)"]
    async fn execute_roundtrip_on_real_kernel() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        Kernel::launch("python3".into(), std::env::temp_dir(), tx, 1).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        async fn next(
            rx: &mut mpsc::UnboundedReceiver<Event>,
            deadline: tokio::time::Instant,
        ) -> Event {
            tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("timed out waiting for kernel event")
                .expect("event channel closed")
        }
        let kernel = loop {
            match next(&mut rx, deadline).await {
                Event::Ready(k) => break *k,
                Event::LaunchFailed { reason, .. } => panic!("launch failed: {reason}"),
                _ => {}
            }
        };
        let msg_id = kernel.execute("print(21 * 2)".into());
        let mut out = String::new();
        let mut language = None;
        loop {
            match next(&mut rx, deadline).await {
                Event::Output { parent, output } if parent == msg_id => {
                    out.push_str(&crate::notebook::join_multiline(&output["text"]));
                }
                Event::LanguageInfo(info) => language = Some(info),
                Event::Done { parent } if parent == msg_id => break,
                Event::Dead(reason) => panic!("kernel died: {reason}"),
                _ => {}
            }
        }
        assert!(out.contains("42"), "expected 42 in stdout, got: {out:?}");
        let language = language.expect("no language_info before the first run finished");
        assert_eq!(language["name"], "python");
        assert_eq!(language["codemirror_mode"]["name"], "ipython", "as the kernel sent it");
    }

    /// complete/inspect replies route back (ignored: needs ipykernel).
    #[tokio::test]
    #[ignore = "spawns a real python kernel (needs ipykernel)"]
    async fn complete_and_inspect_on_real_kernel() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        Kernel::launch("python3".into(), std::env::temp_dir(), tx, 1).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut next = async || {
            tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("timed out waiting for kernel event")
                .expect("event channel closed")
        };
        let kernel = loop {
            if let Event::Ready(k) = next().await {
                break *k;
            }
        };
        let code = "import os\nos.getc";
        let id = kernel.complete(code.into(), code.chars().count());
        loop {
            if let Event::Complete { parent, matches, start, .. } = next().await
                && parent == id
            {
                assert!(
                    matches.iter().any(|m| m.trim_start_matches('.') == "getcwd"),
                    "{matches:?}"
                );
                assert!(start == 13 || start == 12, "token start {start}");
                break;
            }
        }
        let id = kernel.inspect("len".into(), 3);
        loop {
            if let Event::Inspect { parent, text } = next().await
                && parent == id
            {
                assert!(text.is_some_and(|t| t.contains("len")));
                break;
            }
        }
    }

    /// A burst of requests all get answered, and a failed run skips the runs
    /// queued behind it but not other requests (ignored: needs ipykernel).
    #[tokio::test]
    #[ignore = "spawns a real python kernel (needs ipykernel)"]
    async fn burst_and_stop_on_error_on_real_kernel() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        Kernel::launch("python3".into(), std::env::temp_dir(), tx, 1).await;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut next = async || {
            tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("timed out waiting for kernel event")
                .expect("event channel closed")
        };
        let kernel = loop {
            if let Event::Ready(k) = next().await {
                break *k;
            }
        };
        let mut inspects: std::collections::HashSet<String> =
            (0..30).map(|_| kernel.inspect("len".into(), 3)).collect();
        let fails = kernel.execute("1/0".into());
        let skipped = kernel.execute("print('skipped')".into());
        inspects.insert(kernel.inspect("len".into(), 3)); // queued behind, still sent
        let (mut failed, mut skip_done, mut skip_idle) = (false, false, false);
        while !(inspects.is_empty() && failed && skip_done && skip_idle) {
            match next().await {
                Event::Inspect { parent, .. } => {
                    inspects.remove(&parent);
                }
                Event::Done { parent } if parent == fails => failed = true,
                Event::Done { parent } if parent == skipped => skip_done = true,
                Event::Status { parent, busy } if parent == skipped => skip_idle = !busy,
                Event::Output { parent, .. } | Event::ExecutionCount { parent, .. }
                    if parent == skipped =>
                {
                    panic!("the run queued behind a failure ran")
                }
                _ => {}
            }
        }
        // runs queued after the failure has been handled run as usual
        let after = kernel.execute("print('after')".into());
        loop {
            match next().await {
                Event::Output { parent, output } if parent == after => {
                    assert!(crate::notebook::join_multiline(&output["text"]).contains("after"));
                    break;
                }
                Event::Done { parent } if parent == after => panic!("no output from 'after'"),
                _ => {}
            }
        }
    }
}
