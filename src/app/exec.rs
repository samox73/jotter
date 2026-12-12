//! Kernel lifecycle and executions: starting, restarting, running cells, applying kernel events.

use super::*;

impl App {
    /// The status message while the kernel starts.
    fn starting_message(&self) -> String {
        format!("starting kernel '{}'...", self.exec.kernel_name)
    }

    /// Say that the kernel is starting. A message from before the first
    /// frame (new notebook, config warning, unreadable autosave) hasn't been
    /// seen yet, so it stays in front; every key clears the message, so
    /// nothing older can be left.
    pub(super) fn show_kernel_starting(&mut self) {
        let starting = self.starting_message();
        self.message = Some(match self.message.take() {
            Some(unseen) => format!("{unseen} · {starting}"),
            None => starting,
        });
    }

    /// Say that the kernel is ready, behind whatever `show_kernel_starting`
    /// kept in front, if that is still on screen.
    pub(super) fn show_kernel_ready(&mut self, name: &str, origin: &str) {
        let starting = self.starting_message();
        let front = self.message.as_deref().and_then(|m| m.strip_suffix(starting.as_str()));
        let ready = format!("{}kernel '{name}' ready ({origin})", front.unwrap_or_default());
        self.message = Some(ready);
    }

    pub fn spawn_kernel(&mut self) {
        self.show_kernel_starting();
        self.exec.launch += 1;
        self.exec.kernel_starting = true;
        tokio::spawn(Kernel::launch(
            self.exec.kernel_name.clone(),
            self.notebook_dir(),
            self.exec.events_tx.clone(),
            self.exec.launch,
        ));
    }

    fn notebook_dir(&self) -> PathBuf {
        self.path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// `:kernel [name]`: look up the installed kernels; `Event::Kernels`
    /// switches to `name`, or asks.
    pub(super) fn ask_kernel(&mut self, name: &str) {
        let wanted = (!name.is_empty()).then(|| name.to_string());
        tokio::spawn(Kernel::list(wanted, self.notebook_dir(), self.exec.events_tx.clone()));
    }

    /// Move the notebook to kernel `name`: the running one is shut down, and
    /// Ready records the new kernelspec for the next w.
    fn switch_kernel(&mut self, name: String) {
        self.exec.kernel_name = name;
        self.exec.adopt = true;
        self.restart_kernel(false);
    }

    /// A launch came to nothing: say why and drop the runs waiting for it.
    fn no_kernel(&mut self, reason: String) {
        self.exec.kernel_starting = false;
        let dropped = std::mem::take(&mut self.exec.deferred).len();
        self.message = Some(if dropped > 0 {
            format!("{reason} — {dropped} queued run(s) dropped")
        } else {
            reason
        });
    }

    /// Kill the kernel and start a fresh one; `run_all` queues every code
    /// cell to run once it is ready.
    pub(super) fn restart_kernel(&mut self, run_all: bool) {
        self.exec.kernel = None; // drop kills the old process
        self.exec.kernel_busy = false;
        self.forget_executions();
        self.stdin_req = None;
        self.exec.deferred.clear();
        self.spawn_kernel();
        if run_all {
            self.exec.deferred = self
                .notebook
                .cells
                .iter()
                .filter(|c| c.cell_type == "code")
                .filter_map(|c| c.extra.get("id")?.as_str().map(String::from))
                .collect();
            self.exec.follow = true;
            self.message = Some("restarting kernel — then run all".into());
        }
    }

    /// Keys while the kernel waits on `input()`: typed into the status line.
    pub(super) fn on_key_kernel_pick(&mut self, key: KeyEvent) {
        let Some(pick) = &mut self.kernel_pick else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let last = pick.shown().len().saturating_sub(1);
        match key.code {
            KeyCode::Esc if pick.switch => self.kernel_pick = None,
            KeyCode::Esc => {
                self.kernel_pick = None;
                self.no_kernel("no kernel — R to pick one".into());
            }
            KeyCode::Enter => {
                let Some(name) = pick.shown().get(pick.selected).map(|k| k.to_string()) else {
                    return; // nothing matches the filter
                };
                if self.kernel_pick.take().is_some_and(|p| p.switch) {
                    return self.switch_kernel(name);
                }
                // as in jupyterlab, the choice replaces the notebook's
                // kernelspec: Ready records the new one for the next w
                if let Some(meta) = self.notebook.extra.get_mut("metadata")
                    && let Some(meta) = meta.as_object_mut()
                {
                    meta.remove("kernelspec");
                }
                self.exec.kernel_name = name;
                self.spawn_kernel();
            }
            KeyCode::Down | KeyCode::Tab => pick.selected = (pick.selected + 1).min(last),
            KeyCode::Char('n') if ctrl => pick.selected = (pick.selected + 1).min(last),
            KeyCode::Up | KeyCode::BackTab => pick.selected = pick.selected.saturating_sub(1),
            KeyCode::Char('p') if ctrl => pick.selected = pick.selected.saturating_sub(1),
            KeyCode::Backspace => {
                pick.filter.pop();
                pick.selected = 0;
            }
            KeyCode::Char(c) if !ctrl => {
                pick.filter.push(c);
                pick.selected = 0;
            }
            _ => {}
        }
    }

    pub(super) fn on_key_stdin(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.stdin_req = None;
                if let Some(k) = &self.exec.kernel {
                    k.interrupt();
                    self.message = Some("interrupt sent".into());
                }
            }
            KeyCode::Enter | KeyCode::Esc => {
                if let Some(req) = self.stdin_req.take()
                    && let Some(k) = &self.exec.kernel
                {
                    let value = if key.code == KeyCode::Enter { req.buf } else { String::new() };
                    k.reply_input(&req.request, value);
                }
            }
            KeyCode::Backspace => {
                if let Some(r) = &mut self.stdin_req {
                    r.buf.pop();
                }
            }
            KeyCode::Char(c) => {
                if let Some(r) = &mut self.stdin_req {
                    r.buf.push(c);
                }
            }
            _ => {}
        }
    }

    pub(super) fn run_range(&mut self, range: std::ops::Range<usize>) {
        self.exec.follow = range.len() > 1;
        for i in range {
            self.run_cell(i);
        }
    }

    /// Drop all in-flight execution bookkeeping (restart, death, reload).
    pub(super) fn forget_executions(&mut self) {
        self.exec.running.clear();
        self.exec.started.clear();
        self.exec.pending_clear.clear();
        self.exec.half_done.clear();
        self.exec.follow = false;
    }

    /// The code cell an execution's messages route to. Anything else is
    /// dropped: a cell turned markdown mid-run must not gain outputs.
    fn target_cell(&self, parent: &str) -> Option<usize> {
        let &idx = self.exec.running.get(parent)?;
        (self.notebook.cells.get(idx)?.cell_type == "code").then_some(idx)
    }

    /// One of an execution's two end signals arrived; finish on the second.
    fn end_signal(&mut self, parent: String) {
        if !self.exec.running.contains_key(&parent) {
            return; // idle of kernel_info etc., or a forgotten execution
        }
        if self.exec.half_done.insert(parent.clone()) {
            return;
        }
        self.exec.half_done.remove(&parent);
        // gutter timing: wall time from execute_input to the end
        if let (Some(idx), Some(t)) = (self.target_cell(&parent), self.exec.started.get(&parent))
            && let Some(b) = self.rendered.blocks.get_mut(idx)
        {
            b.elapsed = Some(t.elapsed());
        }
        self.exec.running.remove(&parent);
        self.exec.started.remove(&parent);
        self.exec.pending_clear.remove(&parent);
        if self.exec.running.is_empty() {
            self.exec.follow = false;
        }
    }

    pub(super) fn remap_running(&mut self, f: impl Fn(usize) -> Option<usize>) {
        self.exec.running =
            self.exec.running.drain().filter_map(|(k, v)| f(v).map(|v| (k, v))).collect();
    }

    /// A rerun replaces the cell's in-flight executions: the kernel still
    /// runs them, but their outputs must not land among the fresh run's.
    pub(super) fn supersede(&mut self, idx: usize) {
        let exec = &mut self.exec;
        exec.running.retain(|parent, i| {
            let stale = *i == idx;
            if stale {
                exec.started.remove(parent);
                exec.pending_clear.remove(parent);
                exec.half_done.remove(parent);
            }
            !stale
        });
    }

    pub(super) fn run_cell(&mut self, idx: usize) {
        self.supersede(idx);
        let Some(cell) = self.notebook.cells.get_mut(idx) else {
            return;
        };
        if cell.cell_type != "code" {
            return;
        }
        let Some(kernel) = &self.exec.kernel else {
            if self.exec.kernel_starting
                && let Some(id) = cell.extra.get("id").and_then(Value::as_str)
            {
                if !self.exec.deferred.iter().any(|d| d == id) {
                    self.exec.deferred.push(id.to_string());
                }
                self.message =
                    Some(format!("kernel starting — {} cell(s) queued", self.exec.deferred.len()));
            } else {
                self.message = Some("no kernel — R to (re)start one".into());
            }
            return;
        };
        cell.outputs = Some(Vec::new());
        // a fresh run follows its tail, even if the previous output had been
        // scrolled up (rebuild_cell preserves the viewport across rebuilds)
        if let Some(b) = self.rendered.blocks.get_mut(idx) {
            b.out_scroll = usize::MAX;
        }
        let msg_id = kernel.execute(cell.source.clone());
        self.rendered.rebuild_cell(idx, cell);
        self.exec.running.insert(msg_id, idx);
        self.touch_outputs();
    }

    pub fn apply_kernel_event(&mut self, event: Event) {
        match event {
            Event::Ready(kernel) if kernel.launch != self.exec.launch => {
                log::info!("dropping stale kernel from launch {}", kernel.launch);
            }
            Event::Ready(kernel) => {
                self.show_kernel_ready(&kernel.name, &kernel.spec_dir.display().to_string());
                // new notebooks (or ones that never had one) learn their
                // kernelspec, like jupyter writes it; saved with the next w.
                // One chosen with :kernel replaces what was there.
                let adopt = std::mem::take(&mut self.exec.adopt);
                if let Some(meta) = self
                    .notebook
                    .extra
                    .entry("metadata")
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                    && (adopt || !meta.contains_key("kernelspec"))
                {
                    meta.insert(
                        "kernelspec".into(),
                        serde_json::json!({"name": kernel.name,
                            "display_name": kernel.display_name, "language": kernel.language}),
                    );
                    if adopt {
                        meta.remove("language_info"); // the old kernel's; the new one's follows
                    }
                    self.rendered.set_language(&kernel.language);
                }
                if adopt {
                    self.rendered.rebuild_all(&self.notebook); // another language's highlighting
                    // a .py keeps its header verbatim: nothing to save there
                    if !crate::notebook::is_text(&self.path) {
                        self.touch();
                    }
                }
                // IPython completes with jedi (static analysis, slow on big
                // modules) unless told otherwise; the live-object completer
                // answers in milliseconds. Silent: no output, count, history.
                if kernel.language.eq_ignore_ascii_case("python") && !crate::config::get().jedi {
                    kernel.execute_silent("%config Completer.use_jedi = False");
                }
                // letters only: the value goes into code
                let format = &crate::config::get().figure_format;
                if kernel.language.eq_ignore_ascii_case("python")
                    && !format.is_empty()
                    && format.chars().all(|c| c.is_ascii_alphanumeric())
                {
                    kernel.execute_silent(&format!(
                        "%config InlineBackend.figure_format = '{format}'"
                    ));
                }
                self.exec.kernel = Some(*kernel);
                self.exec.kernel_starting = false;
                for id in std::mem::take(&mut self.exec.deferred) {
                    let idx = self
                        .notebook
                        .cells
                        .iter()
                        .position(|c| c.extra.get("id").and_then(Value::as_str) == Some(&id));
                    if let Some(idx) = idx {
                        self.run_cell(idx);
                    }
                }
            }
            Event::LaunchFailed { launch, .. } if launch != self.exec.launch => {}
            Event::LaunchFailed { reason, .. } => self.no_kernel(reason),
            Event::NotFound { launch, .. } if launch != self.exec.launch => {}
            Event::NotFound { wanted, mut kernels, .. } => {
                self.exec.kernel_starting = false; // runs queued so far wait for the pick
                if kernels.is_empty() {
                    self.no_kernel(format!(
                        "kernel '{wanted}' not found, and no other is installed — pip install ipykernel in your venv"
                    ));
                } else {
                    // only kernels for the notebook's language, if there are any
                    let lang = crate::ui::notebook_language(&self.notebook);
                    if kernels.iter().any(|(_, l)| l.eq_ignore_ascii_case(&lang)) {
                        kernels.retain(|(_, l)| l.eq_ignore_ascii_case(&lang));
                    }
                    self.message = Some(format!("kernel '{wanted}' not found"));
                    self.kernel_pick = Some(KernelPick {
                        title: format!("kernel '{wanted}' not found — start which?"),
                        kernels: kernels.into_iter().map(|(n, _)| n).collect(),
                        filter: String::new(),
                        selected: 0,
                        switch: false,
                    });
                }
            }
            Event::Installed(kernels) => self.exec.installed = kernels,
            Event::Kernels { wanted, kernels } => {
                let kernels: Vec<String> = kernels.into_iter().map(|(n, _)| n).collect();
                self.exec.installed.clone_from(&kernels);
                match wanted {
                    Some(name) if kernels.contains(&name) => self.switch_kernel(name),
                    _ if kernels.is_empty() => {
                        self.message = Some("no kernel is installed".into());
                    }
                    // every kernel, not only the notebook's language: the
                    // point is often to change it
                    wanted => {
                        let title = match wanted {
                            Some(name) => format!("kernel '{name}' not found — switch to which?"),
                            None => {
                                format!("kernel '{}' — switch to which?", self.exec.kernel_name)
                            }
                        };
                        self.kernel_pick = Some(KernelPick {
                            title,
                            kernels,
                            filter: String::new(),
                            selected: 0,
                            switch: true,
                        });
                    }
                }
            }
            Event::UpdateDisplay { display_id, output } => {
                // ponytail: scans every output per update; fine for thousands
                // of outputs, index display_ids if it ever shows in profiles
                let mut any = false;
                for (idx, cell) in self.notebook.cells.iter_mut().enumerate() {
                    let mut hit = false;
                    for o in cell.outputs.iter_mut().flatten() {
                        if o["transient"]["display_id"].as_str() == Some(&display_id) {
                            o["data"] = output["data"].clone();
                            o["metadata"] = output["metadata"].clone();
                            hit = true;
                        }
                    }
                    if hit {
                        self.rendered.rebuild_cell(idx, cell);
                        any = true;
                    }
                }
                if any {
                    self.touch_outputs();
                }
            }
            Event::Complete { parent, matches, start, types, .. } => {
                self.on_complete_reply(parent, matches, start, types)
            }
            Event::Inspect { parent, text } => self.on_inspect_reply(parent, text),
            Event::LanguageInfo(info) => {
                // as jupyter writes it; saved with the next w
                self.rendered.set_language_info(&info);
                if let Some(meta) = self
                    .notebook
                    .extra
                    .entry("metadata")
                    .or_insert_with(|| Value::Object(Map::new()))
                    .as_object_mut()
                {
                    meta.insert("language_info".into(), info);
                }
            }
            Event::Output { parent, output } => {
                if let Some(idx) = self.target_cell(&parent) {
                    let cell = &mut self.notebook.cells[idx];
                    if self.exec.pending_clear.remove(&parent) {
                        cell.outputs = Some(Vec::new());
                    }
                    cell.push_output(output);
                    self.rendered.rebuild_cell(idx, cell);
                    self.touch_outputs();
                }
            }
            Event::Clear { parent, wait } => {
                if wait {
                    self.exec.pending_clear.insert(parent);
                } else if let Some(idx) = self.target_cell(&parent) {
                    let cell = &mut self.notebook.cells[idx];
                    cell.outputs = Some(Vec::new());
                    self.rendered.rebuild_cell(idx, cell);
                    self.touch_outputs();
                }
            }
            Event::ExecutionCount { parent, count } => {
                if let Some(idx) = self.target_cell(&parent) {
                    self.notebook.cells[idx].extra.insert("execution_count".into(), count.into());
                    self.touch_outputs();
                    self.exec.started.insert(parent, Instant::now()); // no longer queued
                    if self.exec.follow {
                        self.selected = idx;
                        self.view.manual_scroll = false;
                    }
                }
            }
            Event::Input { request, prompt, password } => {
                // overlays take keys first: close them so typing reaches the box
                if let Some(Overlay::Zoom(_)) = self.overlay.take() {
                    self.message = None; // "zoom — any key closes"
                }
                self.stdin_req = Some(StdinReq { prompt, buf: String::new(), password, request });
            }
            Event::Status { parent, busy } => {
                self.exec.kernel_busy = busy;
                if !busy {
                    self.end_signal(parent);
                }
            }
            Event::Done { parent } => self.end_signal(parent),
            Event::Dead(reason) => {
                self.exec.kernel = None;
                self.exec.kernel_busy = false;
                self.forget_executions();
                self.stdin_req = None;
                self.message = Some(format!("{reason} — R to restart"));
            }
            Event::Info(s) => self.message = Some(s),
        }
    }
}
