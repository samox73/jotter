//! Embedded `nvim --embed --headless` as the cell editor's modal engine
//! (`editor = "auto"` or `"nvim"` in config.toml). jotter keeps rendering
//! everything — nvim owns buffer text, cursor, mode, registers, and macros.
//!
//! Keys go in via `nvim_input`; state comes back with one deferred
//! `nvim_eval` that doubles as a flush barrier (it is answered only after the
//! queued input has been processed). Two round-trips per key on a local pipe
//! (~100 µs each), so the RPC is plain blocking calls from the key handler —
//! no async plumbing.
//! ponytail: full-buffer readback per key instead of nvim_buf_attach diffs —
//! cells are tens of lines; switch to buf_attach if cells ever get huge.

use std::{
    collections::HashMap,
    io::Write,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rmpv::Value;

use crate::editor::{Editor, Mode as EdMode, Outcome};

/// Per-key RPC budget. A local pipe answers in ~100 µs; hitting this means
/// nvim sits in a blocking prompt (hit-enter) or is replaying a long macro —
/// we keep the last known state and resync on the next key.
const KEY: Duration = Duration::from_millis(400);
/// Startup budget: a user config (plugin manager, ...) loads before the
/// first request is answered (runs on a background thread).
const SETUP: Duration = Duration::from_secs(10);
/// Cell-open budget on the UI thread: keeps a slow user hook from freezing
/// the UI for the full startup budget.
const OPEN: Duration = Duration::from_millis(1500);

/// Editor mode, coarse enough for rendering (chip, cursor shape, selection).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ModeKind {
    Normal,
    Insert,
    Visual,
    VisualLine,
    VisualBlock,
    Replace,
    Pending,
    Cmdline,
}

/// The cell editor: the builtin vi subset, or a real nvim behind it.
pub enum Backend {
    Builtin(Editor),
    Nvim(NvimCell),
}

impl Backend {
    pub fn source(&self) -> String {
        match self {
            Backend::Builtin(e) => e.source(),
            Backend::Nvim(c) => c.lines.join("\n"),
        }
    }

    pub fn line_count(&self) -> usize {
        match self {
            Backend::Builtin(e) => e.lines.len(),
            Backend::Nvim(c) => c.lines.len(),
        }
    }

    /// (row, col) in characters.
    pub fn cursor(&self) -> (usize, usize) {
        match self {
            Backend::Builtin(e) => e.cursor,
            Backend::Nvim(c) => c.cursor,
        }
    }

    pub fn mode(&self) -> ModeKind {
        match self {
            Backend::Builtin(e) => match e.mode {
                EdMode::Normal => ModeKind::Normal,
                EdMode::Insert => ModeKind::Insert,
            },
            Backend::Nvim(c) => c.mode_kind(),
        }
    }

    pub fn is_builtin(&self) -> bool {
        matches!(self, Backend::Builtin(_))
    }

    /// Err means the nvim child is gone — the caller falls back to the
    /// builtin editor with `source()` (still served from the cache).
    pub fn input(&mut self, key: KeyEvent) -> Result<Outcome> {
        match self {
            Backend::Builtin(e) => Ok(e.input(key)),
            Backend::Nvim(c) => {
                // jotter-level keys, checked against the last-known mode
                if key.code == KeyCode::Enter
                    && key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::CONTROL)
                {
                    return Ok(Outcome::Run {
                        advance: key.modifiers.contains(KeyModifiers::SHIFT),
                    });
                }
                // exactly "n": Esc must still reach nvim in "no" (cancel
                // operator), "niI" (back to insert), visual, cmdline, ...
                if key.code == KeyCode::Esc && c.mode == "n" {
                    return Ok(Outcome::Exit);
                }
                if let Some(keys) = key_to_nvim(key) {
                    c.feed(&keys)?;
                }
                Ok(Outcome::Continue)
            }
        }
    }

    pub fn click(&mut self, row: usize, col: usize, insert: bool) {
        match self {
            Backend::Builtin(e) => e.click(row, col, insert),
            Backend::Nvim(c) => c.click(row, col, insert),
        }
    }

    /// `A` from cell-selection mode: cursor to last line's end, insert mode.
    pub fn append_end(&mut self) {
        match self {
            Backend::Builtin(e) => e.append_end(),
            Backend::Nvim(c) => {
                let _ = c.feed("GA");
            }
        }
    }

    /// Replace chars [start, end) of the source with `text` and put the
    /// cursor after it (kernel completions).
    pub fn replace_range(&mut self, start: usize, end: usize, text: &str) -> Result<()> {
        match self {
            Backend::Builtin(e) => {
                e.replace_chars(start, end, text);
                Ok(())
            }
            Backend::Nvim(c) => c.replace_range(start, end, text),
        }
    }

    /// Bracketed paste: the whole text in one step (one nvim round trip
    /// instead of two per character, and plugins see one change).
    pub fn paste(&mut self, text: &str) -> Result<()> {
        match self {
            Backend::Builtin(e) => {
                e.paste(text);
                Ok(())
            }
            Backend::Nvim(c) => {
                c.session.req("nvim_paste", vec![text.into(), true.into(), (-1i64).into()])?;
                c.readback()
            }
        }
    }

    /// Visual selection for rendering: (kind, anchor, cursor) in char coords.
    #[allow(clippy::type_complexity)] // two (row, col) pairs, not worth a type
    pub fn visual(&self) -> Option<(ModeKind, (usize, usize), (usize, usize))> {
        match self {
            Backend::Builtin(_) => None,
            Backend::Nvim(c) => match c.mode_kind() {
                k @ (ModeKind::Visual | ModeKind::VisualLine | ModeKind::VisualBlock) => {
                    Some((k, c.anchor, c.cursor))
                }
                _ => None,
            },
        }
    }

    /// Command line being typed inside nvim (`:`/`/`/`?` + content), if any.
    pub fn cmdline(&self) -> Option<&str> {
        match self {
            Backend::Builtin(_) => None,
            Backend::Nvim(c) => (!c.cmdline.is_empty()).then_some(c.cmdline.as_str()),
        }
    }

    /// Status message from the backend (an nvim error, a closed foreign window).
    pub fn take_notice(&mut self) -> Option<String> {
        match self {
            Backend::Builtin(_) => None,
            Backend::Nvim(c) => c.take_notice(),
        }
    }

    /// `:w` inside the cell (BufWriteCmd), or the write half of `:wq`/`:x`/
    /// `ZZ`: commit and save the notebook. `Some(true)` for `:w!`/`:wq!`:
    /// save even if the file changed on disk.
    pub fn take_write_request(&mut self) -> Option<bool> {
        match self {
            Backend::Builtin(_) => None,
            Backend::Nvim(c) => match c.session.rpc.write_requested.swap(0, Ordering::Relaxed) {
                1 => Some(false),
                2 => Some(true),
                _ => None,
            },
        }
    }

    /// Quit intent from inside nvim (`:q`, `:wq`, `ZZ`, ...): leave the cell.
    /// `Some(true)` = discard the edit (`:q!`, `ZQ`) instead of committing.
    pub fn take_quit_request(&mut self) -> Option<bool> {
        match self {
            Backend::Builtin(_) => None,
            Backend::Nvim(c) => match c.session.rpc.quit_requested.swap(0, Ordering::Relaxed) {
                1 => Some(false),
                2 => Some(true),
                _ => None,
            },
        }
    }

    /// Reclaim the nvim session on commit so per-cell buffers (undo history,
    /// marks) survive leaving and re-entering cells.
    pub fn into_session(self) -> Option<NvimSession> {
        match self {
            Backend::Builtin(_) => None,
            Backend::Nvim(c) => Some(c.session),
        }
    }
}

/// crossterm `KeyEvent` -> nvim key notation for `nvim_input()`.
/// None: a key nvim has no notation for (media keys, caps lock, ...).
fn key_to_nvim(key: KeyEvent) -> Option<String> {
    use KeyCode::*;
    // Shift is already baked into Char payloads; it only matters for specials.
    let mut shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let (name, special) = match key.code {
        Char(' ') => ("Space".into(), true),
        Char('<') => ("lt".into(), true),
        Char(c) => {
            shift = false;
            (c.to_string(), false)
        }
        Enter => ("CR".into(), true),
        Esc => ("Esc".into(), true),
        Backspace => ("BS".into(), true),
        Tab => ("Tab".into(), true),
        BackTab => {
            shift = true;
            ("Tab".into(), true)
        }
        Left => ("Left".into(), true),
        Right => ("Right".into(), true),
        Up => ("Up".into(), true),
        Down => ("Down".into(), true),
        Home => ("Home".into(), true),
        End => ("End".into(), true),
        PageUp => ("PageUp".into(), true),
        PageDown => ("PageDown".into(), true),
        Delete => ("Del".into(), true),
        Insert => ("Insert".into(), true),
        F(n) => (format!("F{n}"), true),
        _ => return None,
    };
    let mut mods = String::new();
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        mods.push_str("C-");
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        mods.push_str("M-");
    }
    if special && shift {
        mods.push_str("S-");
    }
    Some(if special || !mods.is_empty() { format!("<{mods}{name}>") } else { name })
}

/// Blocking msgpack-RPC over the child's pipes. A reader thread parses frames;
/// responses land on a channel, the lone notification we register flips a flag.
struct Rpc {
    child: Child,
    stdin: ChildStdin,
    responses: mpsc::Receiver<(u64, Result<Value, String>)>,
    /// Write intent from inside nvim (0 none, 1 write, 2 force write).
    write_requested: Arc<AtomicU8>,
    /// Quit intent from inside nvim (0 none, 1 commit+exit, 2 discard+exit).
    quit_requested: Arc<AtomicU8>,
    next_id: u64,
}

fn rpc_error(err: &Value) -> String {
    // errors arrive as [type, message]
    match err {
        Value::Array(a) => {
            a.iter().rev().find_map(|v| v.as_str()).unwrap_or("unknown error").into()
        }
        v => v.to_string(),
    }
}

impl Rpc {
    fn spawn(user_config: bool) -> Result<Self> {
        // -i NONE -n: no shada/swap files, ever. With the user config,
        // g:jotter is set before init.lua/init.vim so they can opt out of
        // UI-only plugins (`if vim.g.jotter then ... end`). -u NONE also
        // skips nvim's default `filetype plugin indent on`; without it a
        // cell's filetype loads no ftplugin (no commentstring for `gcc`).
        // Disable remote-plugin providers (python3/node/ruby/perl): otherwise
        // ftplugin/python.vim's `has('python3')` probes python3 synchronously
        // (~200+ ms) on the first Python cell entry.
        const NO_PROVIDERS: &str = "let g:loaded_python3_provider = 0 | let g:loaded_python_provider = 0 | let g:loaded_ruby_provider = 0 | let g:loaded_perl_provider = 0 | let g:loaded_node_provider = 0";
        let init: Vec<String> = if user_config {
            vec!["--cmd".into(), format!("let g:jotter = 1 | {NO_PROVIDERS}")]
        } else {
            vec![
                "-u".into(),
                "NONE".into(),
                "--cmd".into(),
                format!("filetype plugin indent on | {NO_PROVIDERS}"),
            ]
        };
        let mut child = Command::new("nvim")
            .args(["--embed", "--headless", "-i", "NONE", "-n"])
            .args(&init)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("spawning nvim (is it installed?)")?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, responses) = mpsc::channel();
        let write_requested = Arc::new(AtomicU8::new(0));
        let quit_requested = Arc::new(AtomicU8::new(0));
        let (wflag, qflag) = (write_requested.clone(), quit_requested.clone());
        std::thread::spawn(move || {
            let mut r = std::io::BufReader::new(stdout);
            while let Ok(v) = rmpv::decode::read_value(&mut r) {
                let Value::Array(items) = v else { continue };
                match items.as_slice() {
                    // response: [1, msgid, error, result]
                    [t, id, err, result] if t.as_u64() == Some(1) => {
                        let Some(id) = id.as_u64() else { continue };
                        let payload =
                            if err.is_nil() { Ok(result.clone()) } else { Err(rpc_error(err)) };
                        if tx.send((id, payload)).is_err() {
                            break;
                        }
                    }
                    // notification: [2, method, params] — jotter hooks only
                    [t, method, params] if t.as_u64() == Some(2) => match method.as_str() {
                        Some("jotter_write") => {
                            // params: [bang], from v:cmdbang / <bang>
                            let bang = params
                                .as_array()
                                .and_then(|p| p.first())
                                .and_then(|b| b.as_u64())
                                .is_some_and(|b| b != 0);
                            wflag.store(if bang { 2 } else { 1 }, Ordering::Relaxed)
                        }
                        Some("jotter_quit") => qflag.store(1, Ordering::Relaxed),
                        Some("jotter_bail") => qflag.store(2, Ordering::Relaxed),
                        _ => {}
                    },
                    _ => {}
                }
            }
        });
        Ok(Self { child, stdin, responses, write_requested, quit_requested, next_id: 0 })
    }

    fn request(&mut self, method: &str, params: Vec<Value>, timeout: Duration) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let msg = Value::Array(vec![0u64.into(), id.into(), method.into(), Value::Array(params)]);
        rmpv::encode::write_value(&mut self.stdin, &msg).context("nvim rpc write")?;
        self.stdin.flush().context("nvim rpc flush")?;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.responses.recv_timeout(left) {
                Ok((rid, payload)) if rid == id => {
                    return payload.map_err(|e| anyhow!("nvim: {e}"));
                }
                Ok(_) => {} // stale response of a timed-out request: drop
                Err(mpsc::RecvTimeoutError::Timeout) => return Err(Busy(method.into()).into()),
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("nvim exited"),
            }
        }
    }
}

/// A reply didn't come within the budget: nvim is alive but blocked (a
/// plugin in a synchronous call, `:!cmd`, a cold machine). The request is
/// still queued in nvim, so the caller keeps the session and reads the
/// state back with the next key instead of giving up on the backend.
#[derive(Debug)]
pub struct Busy(pub String);

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "nvim rpc timeout ({})", self.0)
    }
}

impl std::error::Error for Busy {}

/// Was this error a late reply rather than a dead child?
pub fn is_busy(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Busy>().is_some()
}

impl Drop for Rpc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One nvim child per jotter session, spawned lazily on first cell edit.
pub struct NvimSession {
    rpc: Rpc,
    /// cell key -> nvim buffer handle (msgpack EXT value, echoed back verbatim)
    buffers: HashMap<String, Value>,
    /// RPC budget: KEY while typing, SETUP while opening a cell.
    budget: Duration,
}

impl NvimSession {
    /// `user_config`: load the user's nvim config (config.nvim_user_config).
    pub fn spawn(user_config: bool) -> Result<Self> {
        let mut rpc = Rpc::spawn(user_config)?;
        // channel id (for rpcnotify) is the first element of the api info
        let info = rpc.request("nvim_get_api_info", vec![], SETUP)?;
        let chan = info
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.as_u64())
            .ok_or_else(|| anyhow!("bad nvim_get_api_info reply"))?;
        // :w commits the cell and saves the notebook instead of E32-ing (cell
        // buffers are buftype=acwrite, so writes route through the autocmd;
        // :wq/:x/ZZ send a write before their quit), and quit
        // intent (:q/:wq/:x/ZZ/ZQ) leaves the cell instead of exiting the
        // embedded nvim — quits can't be vetoed after the fact, so the common
        // spellings are rewritten via cmdline abbreviations before they run.
        let mut setup = format!(
            "autocmd BufWriteCmd jotter://* call rpcnotify({chan}, 'jotter_write', v:cmdbang) | setlocal nomodified\n\
             command! -bang JotterQ call rpcnotify({chan}, <bang>0 ? 'jotter_bail' : 'jotter_quit')\n\
             command! -bang JotterWq call rpcnotify({chan}, 'jotter_write', <bang>0) | call rpcnotify({chan}, 'jotter_quit')\n\
             nnoremap ZZ <Cmd>JotterWq<CR>\n\
             nnoremap ZQ <Cmd>JotterQ!<CR>\n"
        );
        // jotter never draws nvim's highlighting or LSP/UI chrome (jotter owns
        // kernel completions/signature help), yet a treesitter highlighter,
        // LSP client, or headless completion plugin attached to `jotter://`
        // buffers compiles queries or spawns servers on FileType/InsertEnter.
        setup += "lua vim.o.laststatus = 0; vim.o.showtabline = 0; vim.treesitter.start = function() end; if vim.lsp then vim.lsp.start = function() return nil end; vim.lsp.buf_attach_client = function() return false end; if vim.lsp.enable then vim.lsp.enable = function() end end end; if vim.diagnostic then pcall(vim.diagnostic.enable, false) end; pcall(function() require('cmp').setup({ enabled = false }) end)\n";
        if user_config {
            // Warm up common cell filetypes and InsertEnter in the background
            // spawn thread so lazy plugins load off the UI thread before cell entry.
            setup += "lua do local b = vim.api.nvim_create_buf(false, true); local orig = vim.api.nvim_get_current_buf(); pcall(vim.api.nvim_set_current_buf, b); pcall(function() vim.bo[b].filetype = 'python' end); pcall(function() vim.bo[b].filetype = 'markdown' end); pcall(vim.cmd, 'doautocmd InsertEnter'); pcall(vim.cmd, 'stopinsert'); pcall(vim.api.nvim_set_current_buf, orig); pcall(vim.cmd, 'bwipeout! ' .. b); for _, w in ipairs(vim.api.nvim_list_wins()) do if vim.api.nvim_win_is_valid(w) and vim.api.nvim_win_get_config(w).relative ~= '' then pcall(vim.api.nvim_win_close, w, true) end end; pcall(vim.cmd, 'silent! only!'); vim.v.errmsg = '' end\n";
        }
        if !user_config {
            // not every ftplugin sets these: Tab must still insert spaces
            // (a literal \t is an IndentationError waiting to happen)
            setup += "set expandtab tabstop=4 shiftwidth=4 softtabstop=4\n";
        }
        for (ab, cmd) in [
            ("q", "JotterQ"),
            ("qa", "JotterQ"),
            ("qall", "JotterQ"),
            ("quit", "JotterQ"),
            ("wq", "JotterWq"), // -bang: :wq! means "write even if readonly", never discard
            ("wqa", "JotterWq"),
            ("x", "JotterWq"),
            ("exit", "JotterWq"),
        ] {
            setup += &format!(
                "cnoreabbrev <expr> {ab} (getcmdtype() ==# ':' && getcmdline() ==# '{ab}') ? '{cmd}' : '{ab}'\n"
            );
        }
        rpc.request("nvim_exec2", vec![setup.into(), Value::Map(vec![])], SETUP)?;
        Ok(Self { rpc, buffers: HashMap::new(), budget: KEY })
    }

    fn req(&mut self, method: &str, params: Vec<Value>) -> Result<Value> {
        self.rpc.request(method, params, self.budget)
    }

    fn cmd(&mut self, command: &str) -> Result<()> {
        self.req("nvim_command", vec![command.into()]).map(|_| ())
    }
}

/// An open editing session on one cell. Owns the session while editing;
/// `Backend::into_session` hands it back on commit.
pub struct NvimCell {
    session: NvimSession,
    /// Cached buffer state, refreshed after every key.
    pub lines: Vec<String>,
    /// (row, col) in characters.
    cursor: (usize, usize),
    /// Raw `mode(1)` string, e.g. "n", "i", "no", "v", "V", "\x16".
    mode: String,
    /// Visual anchor (`getpos('v')`); equals cursor outside visual mode.
    anchor: (usize, usize),
    /// `getcmdtype() .. getcmdline()`; empty outside cmdline mode.
    cmdline: String,
    /// nvim buffer number of this cell (`bufnr()`), to notice when a plugin
    /// switched away from it.
    bufnr: u64,
    /// One-shot status message for jotter (an nvim error, a closed foreign window).
    notice: Option<String>,
}

/// Put nvim back into the cell: leave insert mode, close every floating
/// window (pickers, hovers, popups) and every other split, and show the cell
/// buffer again. `...` = the cell's buffer number.
const RECLAIM: &str = r#"
local buf = ...
pcall(vim.cmd, 'stopinsert')
-- closing one float can close its companions (telescope: prompt + results
-- + preview), so re-check validity for every window
for _, w in ipairs(vim.api.nvim_list_wins()) do
  if vim.api.nvim_win_is_valid(w) and vim.api.nvim_win_get_config(w).relative ~= '' then
    pcall(vim.api.nvim_win_close, w, true)
  end
end
pcall(vim.cmd, 'silent! only!')
if vim.api.nvim_get_current_buf() ~= buf then pcall(vim.api.nvim_set_current_buf, buf) end
"#;

const OPEN_CELL: &str = r#"
local buf, key, lines, ft = ...
pcall(vim.cmd, 'stopinsert')
for _, w in ipairs(vim.api.nvim_list_wins()) do
  if vim.api.nvim_win_is_valid(w) and vim.api.nvim_win_get_config(w).relative ~= '' then
    pcall(vim.api.nvim_win_close, w, true)
  end
end
pcall(vim.cmd, 'silent! only!')
if type(buf) == 'number' and vim.api.nvim_buf_is_valid(buf) then
  vim.api.nvim_set_current_buf(buf)
  local cur = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  local differs = #cur ~= #lines
  if not differs then
    for i = 1, #lines do
      if cur[i] ~= lines[i] then differs = true; break end
    end
  end
  if differs then
    vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
    vim.bo[buf].modified = false
  end
else
  buf = vim.api.nvim_create_buf(false, false)
  vim.api.nvim_set_current_buf(buf)
  vim.api.nvim_buf_set_name(buf, 'jotter://' .. key)
  vim.bo[buf].buftype = 'acwrite'
  vim.bo[buf].undolevels = -1
  if ft ~= '' then
    vim.bo[buf].filetype = ft
  end
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.cmd('setlocal undolevels< nomodified')
end
vim.b[buf].completion = false
vim.wo.wrap = false
vim.wo.foldmethod = 'manual'
vim.wo.signcolumn = 'no'
vim.wo.statuscolumn = ''
vim.wo.winbar = ''
return { buf, vim.fn.bufnr('%') }
"#;

impl NvimCell {
    /// Switch the session to this cell's buffer, creating it on first edit —
    /// per-cell buffers keep undo history and marks across cell switches.
    /// `filetype`: cell language ("python", "markdown", ...) so ftplugins,
    /// indent rules, and filetype-specific user settings apply.
    pub fn open(
        session: NvimSession,
        cell_key: &str,
        source: &str,
        filetype: &str,
    ) -> Result<Self> {
        Self::open_mode(session, cell_key, source, filetype, false)
    }

    /// Like `open`, optionally entering insert mode in the same batch.
    pub fn open_mode(
        mut session: NvimSession,
        cell_key: &str,
        source: &str,
        filetype: &str,
        insert: bool,
    ) -> Result<Self> {
        session.budget = OPEN;
        let src_lines: Vec<Value> = source.split('\n').map(Value::from).collect();
        let ft: String = filetype.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let existing = session.buffers.get(cell_key).cloned().unwrap_or(Value::Nil);
        let reply = session.req(
            "nvim_exec_lua",
            vec![
                OPEN_CELL.into(),
                Value::Array(vec![existing, cell_key.into(), Value::Array(src_lines), ft.into()]),
            ],
        )?;
        let pair = reply.as_array().ok_or_else(|| anyhow!("bad open reply"))?;
        let buf = pair.first().cloned().ok_or_else(|| anyhow!("missing buf handle"))?;
        let bufnr =
            pair.get(1).and_then(|v| v.as_u64()).ok_or_else(|| anyhow!("bad bufnr reply"))?;
        session.buffers.insert(cell_key.into(), buf);
        let mut cell = Self {
            session,
            lines: vec![String::new()],
            cursor: (0, 0),
            mode: "n".into(),
            anchor: (0, 0),
            cmdline: String::new(),
            bufnr,
            notice: None,
        };
        // normalize whatever mode the previous cell edit left behind (and
        // enter insert mode in the same round-trip when requested)
        cell.feed(if insert { "<Esc>i" } else { "<Esc>" })?;
        cell.session.budget = KEY;
        Ok(cell)
    }

    fn mode_kind(&self) -> ModeKind {
        match self.mode.as_bytes().first() {
            _ if self.mode.starts_with("no") => ModeKind::Pending,
            Some(b'i') => ModeKind::Insert,
            Some(b'R') => ModeKind::Replace,
            Some(b'v' | b's') => ModeKind::Visual,
            Some(b'V' | b'S') => ModeKind::VisualLine,
            Some(0x16) => ModeKind::VisualBlock,
            Some(b'c') => ModeKind::Cmdline,
            _ => ModeKind::Normal,
        }
    }

    /// Queue keys, then refresh the cached state.
    fn feed(&mut self, keys: &str) -> Result<()> {
        self.session.req("nvim_input", vec![keys.into()])?;
        self.readback()
    }

    /// One deferred eval doubles as the flush barrier: nvim answers it only
    /// after the queued input has been processed, so the state is post-key.
    ///
    /// jotter draws only the cell buffer: nvim has no UI attached, so a
    /// plugin window (telescope picker, float, split) would be invisible and
    /// its buffer would be read back *as the cell*. When the current buffer
    /// or window isn't the cell's, reclaim nvim and say so instead.
    fn readback(&mut self) -> Result<()> {
        match self.session.req("nvim_eval", vec![self.state_expr().into()]) {
            Ok(v) if Self::is_foreign(&v, self.bufnr) => {
                self.session.req(
                    "nvim_exec_lua",
                    vec![RECLAIM.into(), Value::Array(vec![self.bufnr.into()])],
                )?;
                self.notice = Some(
                    "nvim opened a window/picker — jotter can't draw nvim UI, so it was closed"
                        .into(),
                );
                let v = self.session.req("nvim_eval", vec![self.state_expr().into()])?;
                self.apply_state(v)
            }
            Ok(v) => {
                // no UI is attached, so a failing mapping or command would
                // show nothing: report the error, once
                let err = v.as_array().and_then(|a| a.get(5)).and_then(|e| e.as_str());
                if let Some(line) = err.and_then(|e| e.lines().find(|l| !l.trim().is_empty())) {
                    self.notice = Some(format!("nvim: {}", line.trim()));
                    let _ = self.session.cmd("let v:errmsg = ''");
                }
                self.apply_state(v)
            }
            Err(e) => {
                // Deferred requests queue while nvim sits in a blocking prompt
                // (hit-enter after an error, ...). nvim_get_mode is answered
                // even then — it doubles as the liveness probe; a dead child
                // propagates the original error to trigger the fallback.
                let m = self.session.req("nvim_get_mode", vec![]).map_err(|_| e)?;
                if let Some(mode) = m
                    .as_map()
                    .and_then(|m| m.iter().find(|(k, _)| k.as_str() == Some("mode")))
                    .and_then(|(_, v)| v.as_str())
                {
                    self.mode = mode.into();
                }
                Ok(())
            }
        }
    }

    /// The per-key state query: the cell buffer's text (by number, never
    /// "whatever is current"), cursor, mode, cmdline, visual anchor, the
    /// last error message, and where nvim actually is (for `is_foreign`).
    fn state_expr(&self) -> String {
        format!(
            "[getbufline({}, 1, '$'), getpos('.'), mode(1), getcmdtype() .. getcmdline(), \
             getpos('v'), v:errmsg, bufnr('%'), win_gettype()]",
            self.bufnr
        )
    }

    /// State reply shows nvim outside the cell: another buffer is current,
    /// or the current window is a float/preview/cmdline window.
    fn is_foreign(v: &Value, bufnr: u64) -> bool {
        let Some([.., cur, wintype]) = v.as_array().map(|a| a.as_slice()) else {
            return false;
        };
        cur.as_u64() != Some(bufnr) || wintype.as_str().is_some_and(|t| !t.is_empty())
    }

    /// Status message for jotter, once.
    pub fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    fn apply_state(&mut self, v: Value) -> Result<()> {
        let arr = v.as_array().ok_or_else(|| anyhow!("bad state reply"))?;
        let [lines, curpos, mode, cmdline, vpos, ..] = arr.as_slice() else {
            bail!("bad state reply shape");
        };
        self.lines = lines
            .as_array()
            .ok_or_else(|| anyhow!("bad getline reply"))?
            .iter()
            .map(|l| l.as_str().unwrap_or_default().to_string())
            .collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.mode = mode.as_str().unwrap_or("n").into();
        self.cmdline = cmdline.as_str().unwrap_or_default().into();
        self.cursor = self.pos_to_rc(curpos);
        self.anchor = self.pos_to_rc(vpos);
        Ok(())
    }

    /// `getpos()` -> [bufnum, lnum, col, off]; lnum/col 1-based, col in bytes.
    fn pos_to_rc(&self, pos: &Value) -> (usize, usize) {
        let a = pos.as_array();
        let get =
            |i: usize| a.and_then(|a| a.get(i)).and_then(|v| v.as_u64()).unwrap_or(1) as usize;
        let row = get(1).saturating_sub(1).min(self.lines.len() - 1);
        let bcol = get(2);
        let col = self.lines[row].char_indices().take_while(|(i, _)| i + 1 < bcol).count();
        (row, col)
    }

    /// Char offset into the joined source -> (0-based row, byte col).
    fn byte_pos(&self, offset: usize) -> (usize, usize) {
        let mut left = offset;
        for (row, line) in self.lines.iter().enumerate() {
            let len = line.chars().count();
            if left <= len || row + 1 == self.lines.len() {
                let byte = line.char_indices().nth(left).map_or(line.len(), |(b, _)| b);
                return (row, byte);
            }
            left -= len + 1;
        }
        (0, 0)
    }

    fn replace_range(&mut self, start: usize, end: usize, text: &str) -> Result<()> {
        let (sr, sc) = self.byte_pos(start);
        let (er, ec) = self.byte_pos(end.max(start));
        let replacement: Vec<Value> = text.split('\n').map(Value::from).collect();
        self.session.req(
            "nvim_buf_set_text",
            vec![
                0.into(),
                (sr as u64).into(),
                (sc as u64).into(),
                (er as u64).into(),
                (ec as u64).into(),
                Value::Array(replacement),
            ],
        )?;
        // cursor right after the inserted text (still in insert mode)
        let last = text.rsplit('\n').next().unwrap_or("");
        let rows = text.matches('\n').count();
        let (row, col) = if rows == 0 { (sr, sc + last.len()) } else { (sr + rows, last.len()) };
        self.session.req(
            "nvim_win_set_cursor",
            vec![0.into(), Value::Array(vec![((row + 1) as u64).into(), (col as u64).into()])],
        )?;
        self.readback()
    }

    /// Mouse click: place the cursor; optionally enter insert (double click).
    /// Best-effort — a dead child surfaces on the next key instead.
    fn click(&mut self, row: usize, col: usize, insert: bool) {
        let row = row.min(self.lines.len().saturating_sub(1));
        let line = &self.lines[row];
        let byte = line.char_indices().nth(col).map_or(line.len(), |(i, _)| i);
        let _ = self.session.req(
            "nvim_win_set_cursor",
            vec![0.into(), Value::Array(vec![((row + 1) as u64).into(), (byte as u64).into()])],
        );
        if insert && self.mode == "n" {
            let _ = self.feed("i");
        } else {
            let _ = self.readback();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn key_notation_table() {
        let k = |code, m| key_to_nvim(key(code, m)).unwrap();
        use KeyCode::*;
        use KeyModifiers as M;
        assert_eq!(k(Char('a'), M::NONE), "a");
        assert_eq!(k(Char('A'), M::SHIFT), "A"); // shift baked into the char
        assert_eq!(k(Char('<'), M::NONE), "<lt>");
        assert_eq!(k(Char(' '), M::NONE), "<Space>");
        assert_eq!(k(Char('r'), M::CONTROL), "<C-r>");
        assert_eq!(k(Char('x'), M::ALT), "<M-x>");
        assert_eq!(k(Esc, M::NONE), "<Esc>");
        assert_eq!(k(Enter, M::NONE), "<CR>");
        assert_eq!(k(Backspace, M::NONE), "<BS>");
        assert_eq!(k(BackTab, M::NONE), "<S-Tab>");
        assert_eq!(k(F(5), M::NONE), "<F5>");
        assert_eq!(k(Left, M::CONTROL | M::SHIFT), "<C-S-Left>");
        assert_eq!(key_to_nvim(key(CapsLock, M::NONE)), None);
    }

    /// A blocked nvim (a synchronous shell call here, a plugin in real life)
    /// reports busy instead of losing the session; the state comes back
    /// once it answers again. `cargo test -- --ignored busy_nvim`.
    #[test]
    #[ignore = "spawns a real nvim"]
    fn busy_nvim_keeps_the_session() {
        let session = NvimSession::spawn(false).expect("spawn nvim");
        let mut c = NvimCell::open(session, "busy", "keep me", "").expect("open");
        let t0 = Instant::now();
        // sh, not $SHELL: `sleep 0.7` is an error in nushell and returns at once
        let err = c.feed(":set shell=sh | call system('sleep 0.7')<CR>").unwrap_err();
        assert!(is_busy(&err), "not reported as busy: {err:#}");
        assert!(t0.elapsed() < Duration::from_secs(2), "gave up within the budgets");
        std::thread::sleep(Duration::from_millis(800));
        c.feed("").expect("the session survived");
        assert_eq!((c.lines[0].as_str(), c.mode.as_str()), ("keep me", "n"));
    }

    /// No UI is attached, so an error reaches the user only through
    /// `v:errmsg`: a failing Lua mapping, `vim.notify` at error level and a
    /// bad command each give one notice. `cargo test -- --ignored nvim_errors`.
    #[test]
    #[ignore = "spawns a real nvim"]
    fn nvim_errors_become_notices() {
        let session = NvimSession::spawn(false).expect("spawn nvim");
        let mut c = NvimCell::open(session, "errors", "x", "").expect("open");
        assert_eq!(c.take_notice(), None);
        c.session.cmd("nnoremap Q <Cmd>lua error('boom')<CR>").unwrap();
        for (keys, want) in [
            ("Q", "boom"),
            (":lua vim.notify('loud', vim.log.levels.ERROR)<CR>", "loud"),
            (":nosuchcommand<CR>", "E492"),
        ] {
            // a multi-line message (the Lua error and its traceback) makes
            // nvim wait a second when no UI is attached: busy until then, and
            // the notice comes with the next key
            if c.feed(keys).is_err() {
                std::thread::sleep(Duration::from_millis(1200));
                c.feed("").unwrap();
            }
            let notice = c.take_notice().unwrap_or_default();
            assert!(notice.starts_with("nvim: ") && notice.contains(want), "{keys}: {notice:?}");
            c.feed("l").unwrap();
            assert_eq!(c.take_notice(), None, "{keys}: shown once");
        }
        assert_eq!((c.lines[0].as_str(), c.mode.as_str()), ("x", "n"));
    }

    /// Without the user config (-u NONE) the cell's filetype still loads its
    /// ftplugin, so `gcc` has a commentstring.
    /// `cargo test -- --ignored clean_nvim` (needs nvim >= 0.10 on PATH).
    #[test]
    #[ignore = "spawns a real nvim"]
    fn clean_nvim_loads_ftplugins() {
        let session = NvimSession::spawn(false).expect("spawn nvim");
        let mut c = NvimCell::open(session, "ftplugin", "x = 1", "python").expect("open");
        c.feed("gcc").unwrap();
        assert_eq!(c.lines[0], "# x = 1");
    }

    /// Issue #15: nvim wraps at its own headless 80 columns, not where
    /// jotter does, so display-line motions (`gj`/`gk`, a common `j`/`k`
    /// remap) must not stay inside a long line.
    #[test]
    #[ignore = "spawns a real nvim"]
    fn display_line_motions_move_by_line() {
        let long = format!("print('{} — tail')", "x".repeat(100));
        let session = NvimSession::spawn(false).expect("spawn nvim");
        let mut c =
            NvimCell::open(session, "wrap", &format!("a\n{long}\nb"), "python").expect("open");
        c.feed("2G$gk").unwrap();
        assert_eq!(c.cursor.0, 0);
        c.feed("2G0gj").unwrap();
        assert_eq!(c.cursor.0, 2);
    }

    /// M0 spike + M1/M2 exit criteria against a real nvim:
    /// `cargo test -- --ignored nvim_spike` (needs nvim on PATH).
    #[test]
    #[ignore = "spawns a real nvim"]
    fn nvim_spike() {
        let session = NvimSession::spawn(false).expect("spawn nvim");
        let mut c =
            NvimCell::open(session, "spike", "one two\nthree four\nfive", "").expect("open");
        assert_eq!(c.lines, ["one two", "three four", "five"]);
        assert_eq!((c.mode.as_str(), c.cursor), ("n", (0, 0)));

        // operator-pending is visible through the flush barrier (no race)
        c.feed("d").unwrap();
        assert_eq!(c.mode, "no");
        c.feed("w").unwrap();
        assert_eq!((c.lines[0].as_str(), c.mode.as_str()), ("two", "n"));

        // ciw + insert-mode typing
        c.feed("ciw").unwrap();
        assert_eq!((c.lines[0].as_str(), c.mode.as_str()), ("", "i"));
        c.feed("hello").unwrap();
        assert_eq!(c.lines[0], "hello");
        c.feed("<Esc>").unwrap();
        assert_eq!((c.mode.as_str(), c.cursor), ("n", (0, 4)));

        // x, undo
        c.feed("x").unwrap();
        assert_eq!(c.lines[0], "hell");
        c.feed("u").unwrap();
        assert_eq!(c.lines[0], "hello");
        // walk history to the start: the initial fill is not undoable (a
        // fourth u must not empty the buffer), then redo back to "hello"
        c.feed("uuu").unwrap();
        assert_eq!(c.lines, ["one two", "three four", "five"]);
        c.feed("<C-r><C-r>").unwrap();
        assert_eq!(c.lines[0], "hello");

        // counts
        c.feed("gg3j").unwrap();
        assert_eq!(c.cursor.0, 2);

        // named register yank/paste
        c.feed("gg\"ayy").unwrap();
        c.feed("j\"ap").unwrap();
        assert_eq!(c.lines, ["hello", "three four", "hello", "five"]);

        // `.` repeat
        c.feed("ggx").unwrap();
        c.feed("j.").unwrap();
        assert_eq!((c.lines[0].as_str(), c.lines[1].as_str()), ("ello", "hree four"));
        c.feed("uu").unwrap();

        // macro: qa A!<Esc> q, replay with @a
        c.feed("gg").unwrap();
        c.feed("qa").unwrap();
        c.feed("A!").unwrap();
        c.feed("<Esc>").unwrap();
        c.feed("q").unwrap();
        c.feed("j@a").unwrap();
        assert_eq!((c.lines[0].as_str(), c.lines[1].as_str()), ("hello!", "three four!"));

        // visual line selection readback
        c.feed("ggVj").unwrap();
        assert_eq!(c.mode_kind(), ModeKind::VisualLine);
        assert_eq!((c.anchor.0, c.cursor.0), (0, 1));
        c.feed("<Esc>").unwrap();

        // completion splice: replace "hel" in "hello!" mid-insert, cursor after
        c.feed("gg0i").unwrap();
        let mut b = Backend::Nvim(c);
        b.replace_range(0, 3, "HEL").unwrap();
        assert_eq!(b.source().lines().next(), Some("HELlo!"));
        assert_eq!((b.cursor(), b.mode()), ((0, 3), ModeKind::Insert));
        let Backend::Nvim(mut c) = b else { unreachable!() };
        c.feed("<Esc>").unwrap();

        // Tab inserts spaces, never a literal tab (clean-config expandtab)
        c.feed("o<Tab>t<Esc>").unwrap();
        assert!(c.lines.iter().any(|l| l == "    t"), "{:?}", c.lines);
        c.feed("u").unwrap();

        // a plugin-style float stealing focus is closed; the cell survives
        // (two floats where closing the first closes the second, like telescope)
        c.feed(":lua local function f(t) local b = vim.api.nvim_create_buf(false, true); vim.api.nvim_buf_set_lines(b, 0, -1, false, {t}); return vim.api.nvim_open_win(b, true, {relative='editor', row=1, col=1, width=10, height=1}) end; local r = f('RESULTS'); local p = f('PICKER'); vim.api.nvim_create_autocmd('WinClosed', {pattern = tostring(p), once = true, callback = function() pcall(vim.api.nvim_win_close, r, true) end})<CR>").unwrap();
        assert!(c.lines.iter().all(|l| l != "PICKER"), "{:?}", c.lines);
        assert!(c.take_notice().is_some());
        assert_eq!(c.mode_kind(), ModeKind::Normal);
        // ...and so is a split onto another buffer (e.g. a file opened from it)
        c.feed(":new<CR>").unwrap();
        assert!(c.lines.len() > 1, "cell text still read back: {:?}", c.lines);
        assert!(c.take_notice().is_some());

        // cmdline echo (blind-cmdline mitigation)
        c.feed(":").unwrap();
        c.feed("wq").unwrap();
        assert_eq!((c.mode_kind(), c.cmdline.as_str()), (ModeKind::Cmdline, ":wq"));
        c.feed("<Esc>").unwrap();

        // latency: the plan's gate is < 1 ms per key (2 RPC round-trips)
        let t0 = Instant::now();
        for _ in 0..50 {
            c.feed("j").unwrap();
            c.feed("k").unwrap();
        }
        let per_key = t0.elapsed() / 100;
        println!("per-key round-trip: {per_key:?}");
        assert!(per_key < Duration::from_millis(1), "per-key {per_key:?} >= 1 ms");
    }

    /// The jotter-level key intercepts on the Backend surface (what app.rs
    /// relies on): `cargo test -- --ignored backend_intercepts`.
    #[test]
    #[ignore = "spawns a real nvim"]
    fn backend_intercepts() {
        let session = NvimSession::spawn(false).expect("spawn nvim");
        let cell = NvimCell::open(session, "intercepts", "abc", "python").expect("open");
        let mut b = Backend::Nvim(cell);

        // Shift+Enter runs in any mode; Esc in normal mode exits the cell
        let run = b.input(key(KeyCode::Enter, KeyModifiers::SHIFT)).unwrap();
        assert!(matches!(run, Outcome::Run { advance: true }));
        assert!(matches!(b.input(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap(), Outcome::Exit));

        // Esc in insert mode forwards to nvim instead of exiting
        b.input(key(KeyCode::Char('i'), KeyModifiers::NONE)).unwrap();
        assert_eq!(b.mode(), ModeKind::Insert);
        assert!(matches!(
            b.input(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap(),
            Outcome::Continue
        ));
        assert_eq!(b.mode(), ModeKind::Normal);

        // visual mode reaches the render surface; Esc cancels it (no exit)
        b.input(key(KeyCode::Char('v'), KeyModifiers::NONE)).unwrap();
        assert!(b.visual().is_some());
        assert!(matches!(
            b.input(key(KeyCode::Esc, KeyModifiers::NONE)).unwrap(),
            Outcome::Continue
        ));
        assert!(b.visual().is_none());

        // :w routes through the BufWriteCmd hook into the write flag
        for c in [':', 'w'] {
            b.input(key(KeyCode::Char(c), KeyModifiers::NONE)).unwrap();
        }
        assert_eq!(b.cmdline(), Some(":w"));
        b.input(key(KeyCode::Enter, KeyModifiers::NONE)).unwrap();
        assert_eq!(b.take_write_request(), Some(false));
        assert_eq!(b.take_write_request(), None);
        assert_eq!(b.source(), "abc");

        // quit and write intent from the cmdline and ZZ/ZQ: quits leave the
        // cell instead of killing nvim (bang = discard), writes save the
        // notebook (bang = even if it changed on disk)
        let mut cmd = |keys: &str| {
            for c in keys.chars() {
                b.input(key(KeyCode::Char(c), KeyModifiers::NONE)).unwrap();
            }
            b.input(key(KeyCode::Enter, KeyModifiers::NONE)).unwrap();
            (b.take_write_request(), b.take_quit_request())
        };
        assert_eq!(cmd(":w!"), (Some(true), None));
        assert_eq!(cmd(":update"), (None, None)); // nothing modified: no write
        assert_eq!(cmd(":q"), (None, Some(false)));
        assert_eq!(cmd(":q!"), (None, Some(true)));
        assert_eq!(cmd(":wq"), (Some(false), Some(false)));
        assert_eq!(cmd(":wq!"), (Some(true), Some(false))); // write-forced, not discard
        assert_eq!(cmd(":x"), (Some(false), Some(false)));
        assert_eq!(cmd(":qa"), (None, Some(false)));
        assert_eq!(cmd("ZZ"), (Some(false), Some(false))); // plain keys + noop Enter
        assert_eq!(cmd("ZQ"), (None, Some(true)));
        assert_eq!(b.take_quit_request(), None);
        // nvim survived all of it: a real edit still round-trips
        b.input(key(KeyCode::Char('x'), KeyModifiers::NONE)).unwrap();
        assert_eq!(b.source(), "bc");
    }
}
