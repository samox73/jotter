mod app;
mod config;
mod editor;
mod gendocs;
mod kernel;
mod latex;
mod log;
mod notebook;
mod nvim;
mod percent;
mod recolor;
mod shm;
mod ui;

use std::path::PathBuf;

use anyhow::{Context, Result};
use app::{Action, App};
use clap::{CommandFactory, Parser};
use crossterm::{
    cursor::SetCursorStyle,
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, Event, EventStream, KeyEventKind,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate},
};
use futures::{FutureExt, StreamExt};
use tokio::sync::mpsc;

/// A fast Jupyter notebook TUI
///
/// Open, edit and run .ipynb notebooks (or .py scripts with `# %%` cell
/// markers) in the terminal, with vim keys, inline plots and rendered LaTeX.
/// Press ? inside for the keys.
///
/// Documentation: https://samox73.github.io/jotter/
#[derive(Parser)]
#[command(name = "jotter", version, args_conflicts_with_subcommands = true)]
struct Args {
    #[command(subcommand)]
    command: Option<Subcommand>,
    /// Notebook to open: .ipynb, or .py in jupytext's percent format / a plain
    /// script (outputs stay in memory). None: a scratchpad; `:w name` saves it
    notebook: Option<PathBuf>,
    /// Kernelspec name (default: the notebook's kernelspec, then python3)
    #[arg(long)]
    kernel: Option<String>,
    /// Disable inline graphics (kitty/sixel)
    #[arg(long)]
    no_images: bool,
    /// Append a debug log (jotter + kernel wire) to this file
    #[arg(long)]
    log: Option<PathBuf>,
    /// Write docs reference pages, man page and completions into DIR
    #[arg(long, hide = true, value_name = "DIR")]
    generate: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
enum Subcommand {
    /// Open the config file in $VISUAL/$EDITOR (a notebook of that name: `./config`)
    Config,
}

/// Copy `text` to the system clipboard via OSC 52 (works over ssh/tmux).
fn osc52(text: &str) {
    use std::io::Write;

    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]52;c;{b64}\x07");
    let _ = out.flush();
}

/// Physically clear the screen. (`Terminal::clear` would also query the
/// cursor position, which fails on terminals that don't answer DSR.)
fn clear_screen() {
    use crossterm::terminal::{Clear, ClearType};
    let _ = crossterm::execute!(std::io::stdout(), Clear(ClearType::All));
}

/// tmux speaks no kitty keyboard protocol, but with `extended-keys on` it
/// reports Shift+Enter to a program that asks (modifyOtherKeys). Only in
/// its csi-u format though: crossterm can't parse the default xterm one,
/// which would turn Shift+Enter from Enter into nothing.
fn tmux_csi_u() -> bool {
    static CSI_U: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CSI_U.get_or_init(|| {
        std::env::var_os("TMUX").is_some()
            && std::process::Command::new("tmux")
                .args(["show", "-sv", "extended-keys-format"])
                .output()
                .is_ok_and(|o| o.stdout.trim_ascii() == b"csi-u")
    })
}

fn enter_extras(enhanced: bool) {
    use std::io::Write;
    if enhanced {
        let _ = crossterm::execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    } else if tmux_csi_u() {
        let _ = write!(std::io::stdout(), "\x1b[>4;1m");
    }
    let _ = crossterm::execute!(
        std::io::stdout(),
        EnableMouseCapture,
        EnableFocusChange,
        EnableBracketedPaste
    );
}

fn leave_extras(enhanced: bool) {
    let _ = crossterm::execute!(
        std::io::stdout(),
        DisableMouseCapture,
        DisableFocusChange,
        DisableBracketedPaste
    );
    if enhanced {
        let _ = crossterm::execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    } else if tmux_csi_u() {
        use std::io::Write;
        let _ = write!(std::io::stdout(), "\x1b[>4;0m");
        let _ = std::io::stdout().flush();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(dir) = args.generate {
        return gendocs::generate(Args::command(), &dir);
    }
    if let Some(Subcommand::Config) = args.command {
        return edit_config();
    }
    let notebook = args.notebook.unwrap_or_default(); // empty: scratchpad
    let config_warning = config::init();
    log::init(args.log.as_deref())?; // bad log path: fail loudly before the alt screen
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let mut app = App::open(notebook, args.kernel, events_tx)?; // parse errors print before the alt screen
    if let Some(warning) = config_warning {
        app.message = Some(warning);
    }
    if !args.no_images {
        std::thread::spawn(latex::warmup_fonts);
    }

    let mut terminal = ratatui::init(); // installs a panic hook that restores the terminal
    // The alternate screen may still hold a killed session's frame (kill -9
    // can't restore the terminal): ratatui's first frame only writes cells
    // that differ from a *blank* screen, so blank it for real first.
    clear_screen();
    // Two round trips before EventStream claims stdin, each ending at a
    // reply every terminal sends (DSR, DA1) so the timeouts only matter for
    // a terminal that answers nothing: the graphics protocol and cell size
    // (jOtter doesn't start without one), then the colours for recolouring
    // plots together with the keyboard protocol (Shift+Enter, Ctrl+Enter as
    // distinct keys).
    let picker = if args.no_images {
        None
    } else {
        ratatui_image::picker::Picker::from_query_stdio_with_options(
            ratatui_image::picker::cap_parser::QueryStdioOptions {
                timeout: std::time::Duration::from_secs(1),
                ..Default::default()
            },
        )
        .ok()
        .filter(|p| p.protocol_type() != ratatui_image::picker::ProtocolType::Halfblocks)
    };
    if picker.is_none() && !args.no_images {
        let _ = ratatui::try_restore();
        anyhow::bail!(
            "this terminal has no graphics protocol (kitty graphics, sixel or iTerm2), which \
             jOtter needs: use kitty, Ghostty, foot or WezTerm, or pass --no-images"
        );
    }
    app.spawn_kernel();
    // kitty graphics on this machine: images go through shared memory. Not
    // under tmux: the terminal's reply comes after tmux's own to the same
    // round trip (and would be read as keys), and a session can be attached
    // from another machine later.
    let probe = picker
        .as_ref()
        .filter(|p| {
            p.protocol_type() == ratatui_image::picker::ProtocolType::Kitty && !p.tmux_detected()
        })
        .and_then(|_| shm::probe());
    let (palette, enhanced, reply) = recolor::query(probe.as_deref().unwrap_or(""));
    if probe.is_some() {
        shm::probe_done(&reply);
    }
    recolor::init(palette.filter(|_| picker.is_some() && config::get().recolor_plots));
    // kitty keeps images across a crashed session: drop them all
    if picker
        .as_ref()
        .is_some_and(|p| p.protocol_type() == ratatui_image::picker::ProtocolType::Kitty)
    {
        use std::io::Write;
        let tmux = picker.as_ref().is_some_and(|p| p.tmux_detected());
        let clear = ui::tmux_wrap("\x1b_Ga=d,d=A,q=2\x1b\\".into(), tmux);
        let _ = write!(std::io::stdout(), "{clear}");
        let _ = std::io::stdout().flush();
    }
    app.rendered.set_picker(picker);

    app.keyboard_protocol = enhanced;
    ::log::info!(
        "terminal: graphics {}{}, keyboard protocol {}",
        app.rendered.graphics_summary(),
        if shm::enabled() { " through shared memory" } else { "" },
        if enhanced { "kitty" } else { "legacy" }
    );
    enter_extras(enhanced);
    // A panic unwinds through here: ratatui's hook has already left the
    // alternate screen and printed the message, and this path switches off
    // the modes it doesn't know about (mouse, paste, keyboard protocol) and
    // keeps the unsaved work as the recovery copy.
    let result =
        std::panic::AssertUnwindSafe(run(&mut terminal, &mut app, &mut events_rx, enhanced))
            .catch_unwind()
            .await;
    // the last frame's images queue their deletes at drop like replaced
    // ones, and the loop that wrote those is over: write them here
    app.rendered.blocks.clear();
    let _ = ui::flush_kitty_deletes(&mut std::io::stdout());
    leave_extras(enhanced);
    let _ = crossterm::execute!(std::io::stdout(), SetCursorStyle::DefaultUserShape);
    // The terminal may be gone (closed under us). ratatui::restore() and
    // Terminal's Drop report failures with eprintln!, which panics on a dead
    // tty and then aborts from ratatui's panic hook; so try, and skip Drop.
    let _ = ratatui::try_restore();
    let _ = terminal.show_cursor();
    std::mem::forget(terminal);
    match result {
        Ok(result) => result,
        Err(payload) => {
            app.maybe_autosave();
            std::panic::resume_unwind(payload)
        }
    }
}

async fn run(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    kernel_events: &mut mpsc::UnboundedReceiver<kernel::Event>,
    enhanced: bool,
) -> Result<()> {
    let mut term_events = EventStream::new();
    use tokio::signal::unix::{SignalKind, signal};
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sighup = signal(SignalKind::hangup())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut cursor_mode: Option<nvim::ModeKind> = None;
    // display updates get their images on worker threads (ui::Preparer)
    let (prepared_tx, mut prepared) = mpsc::unbounded_channel();
    let mut preparer = ui::Preparer::start(prepared_tx);
    // Autosave sidecar tick; writes only when something changed since last time.
    let mut autosave =
        tokio::time::interval(std::time::Duration::from_secs(config::get().autosave_secs.max(1)));
    while !app.should_quit {
        // modal cursor shape: block in normal, bar in insert, underline in replace
        let mode = app.editor.as_ref().map(|e| e.mode());
        if mode != cursor_mode {
            let style = match mode {
                Some(nvim::ModeKind::Insert) => SetCursorStyle::SteadyBar,
                Some(nvim::ModeKind::Replace) => SetCursorStyle::SteadyUnderScore,
                Some(_) => SetCursorStyle::SteadyBlock,
                None => SetCursorStyle::DefaultUserShape,
            };
            let _ = crossterm::execute!(std::io::stdout(), style);
            cursor_mode = mode;
        }
        // One synchronized update per frame (terminals without it ignore
        // the mode), so the terminal never shows a half-drawn frame. Except
        // a frame that sends a new kitty image: kitty paints a snapshot of
        // the screen while an update is open, and with a multi-megabyte
        // transmit inside it that snapshot now and then comes up with no
        // images at all, which blanks frames of an inline animation. Such
        // a frame is a single write anyway.
        let sync = !ui::take_kitty_transmit();
        let _ = ui::flush_kitty_transmits(&mut std::io::stdout());
        if sync {
            let _ = crossterm::queue!(std::io::stdout(), BeginSynchronizedUpdate);
        }
        let start = std::time::Instant::now();
        let drawn = terminal.draw(|frame| ui::draw(frame, app));
        if !sync {
            ::log::debug!("image: transmit frame {:.1} ms", start.elapsed().as_secs_f64() * 1e3);
        }
        // ended even when the draw failed: a terminal left inside a
        // synchronized update stops painting until its timeout
        if sync {
            let _ = crossterm::execute!(std::io::stdout(), EndSynchronizedUpdate);
        }
        // Replaced images are deleted only now, after the update that placed
        // their successors: kitty shows a snapshot of the screen for the
        // whole update, and the snapshot still needs the old image (deleting
        // it inside the update blanked an animation's frames now and then).
        let deleted = ui::flush_kitty_deletes(&mut std::io::stdout());
        drawn?;
        deleted?;
        tokio::select! {
            maybe_event = term_events.next() => {
                let Some(event) = maybe_event else { break };
                let mut event = event?;
                // Keys that arrived together (a paste, a macro, repeat
                // outrunning the frame rate) are all handled before the one
                // redraw; a frame per key would cost a full redraw each.
                // Mouse and other events still draw at once: mouse hits
                // resolve against the last frame.
                loop {
                    let is_key = matches!(event, Event::Key(_) | Event::Paste(_));
                    match on_term_event(app, event) {
                        Action::None => {}
                        Action::ExternalEdit => {
                            external_edit(terminal, app, enhanced);
                            break;
                        }
                        Action::Copy(text) => osc52(&text),
                    }
                    if !is_key || app.should_quit || !crossterm::event::poll(std::time::Duration::ZERO)? {
                        break;
                    }
                    event = crossterm::event::read()?;
                }
            },
            Some(event) = kernel_events.recv() => {
                // Drain whatever else queued up before redrawing once. The
                // drain is cheap, so a kernel can't outrun it; applying is
                // the work, and a display updated faster than its images
                // decode (an inline animation) keeps only its latest update,
                // so the screen shows the newest frame instead of freezing
                // behind the backlog.
                let mut queued = vec![event];
                while let Ok(event) = kernel_events.try_recv() {
                    queue_kernel_event(&mut queued, event);
                }
                for event in queued {
                    match (event, app.rendered.fit_owned()) {
                        (kernel::Event::UpdateDisplay { display_id, output }, Some((picker, width))) => {
                            preparer.submit(display_id, output, picker, width);
                        }
                        (event, _) => app.apply_kernel_event(event),
                    }
                }
            }
            Some(first) = prepared.recv() => {
                // several at once: the newest of each display is shown, the
                // others were prepared for nothing
                let mut newest: Vec<ui::Prepared> = Vec::new();
                let mut next = Some(first);
                while let Some(update) = next {
                    if preparer.accept(&update) {
                        newest.retain(|u| u.display_id != update.display_id);
                        newest.push(update);
                    }
                    next = prepared.try_recv().ok();
                }
                for update in newest {
                    app.apply_prepared(update);
                }
            }
            // terminal closed / killed: keep the work, restore the terminal,
            // and let Drop take the kernel down with us
            _ = sigterm.recv() => app.on_signal("SIGTERM"),
            _ = sighup.recv() => app.on_signal("SIGHUP"),
            _ = sigint.recv() => app.on_signal("SIGINT"),
            // fallback for terminals without focus events, then the sidecar
            _ = autosave.tick() => {
                app.check_disk();
                app.maybe_autosave();
            }
        }
    }
    Ok(())
}

/// Add `event` to the batch, dropping earlier updates of the same display:
/// each replaces the whole output, so only the last one matters.
fn queue_kernel_event(queued: &mut Vec<kernel::Event>, event: kernel::Event) {
    if let kernel::Event::UpdateDisplay { display_id, .. } = &event {
        queued.retain(
            |e| !matches!(e, kernel::Event::UpdateDisplay { display_id: d, .. } if d == display_id),
        );
    }
    queued.push(event);
}

fn on_term_event(app: &mut App, event: Event) -> Action {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => return app.on_key(key),
        Event::Paste(text) => app.on_paste(text),
        Event::Mouse(mouse) => app.on_mouse(mouse),
        // reflow happens on redraw; images need a rebuild if the font changed
        Event::Resize(..) => app.rendered.on_resize(&app.notebook),
        // nvim-autoread-style external change detection
        Event::FocusGained => app.check_disk(),
        _ => {} // focus etc. -> redraw on next loop
    }
    Action::None
}

/// `$VISUAL` is a shell command, as for git: `emacs -nw -Q`, `code --wait`,
/// `~/bin/ed`. The file travels as `$1`, so the shell never re-parses it.
fn editor_command(editor: &str, file: &std::path::Path) -> std::process::Command {
    let mut c = std::process::Command::new("sh");
    c.arg("-c").arg(format!("{editor} \"$@\"")).arg("jotter").arg(file);
    c
}

fn editor_from_env() -> String {
    std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into())
}

/// `jotter config`: open the config file in $VISUAL/$EDITOR, then say what is
/// wrong with it, if anything.
fn edit_config() -> Result<()> {
    let path = config::path().context("no $HOME or $XDG_CONFIG_HOME to keep a config in")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let editor = editor_from_env();
    let status = editor_command(&editor, &path).status().with_context(|| editor.clone())?;
    anyhow::ensure!(status.success(), "{editor} exited with {status}");
    if let Some(warning) = config::init() {
        anyhow::bail!(warning);
    }
    Ok(())
}

/// Suspend the TUI, open the selected cell in $VISUAL/$EDITOR, read it back.
fn external_edit(terminal: &mut ratatui::DefaultTerminal, app: &mut App, enhanced: bool) {
    let Some(cell) = app.notebook.cells.get(app.selected) else {
        return;
    };
    let suffix = app.rendered.edit_suffix(cell);
    let tmp = std::env::temp_dir().join(format!("jotter-cell-{}.{suffix}", std::process::id()));
    let editor_cmd = editor_from_env();

    let result = std::fs::write(&tmp, &cell.source).and_then(|()| {
        leave_extras(enhanced);
        ratatui::restore();
        let status = editor_command(&editor_cmd, &tmp).status();
        *terminal = ratatui::init();
        clear_screen(); // the editor's screen is not ours to diff against
        enter_extras(enhanced);
        status
    });
    match result {
        Ok(status) if status.success() => match std::fs::read_to_string(&tmp) {
            Ok(source) => app.apply_external_edit(source),
            Err(e) => app.message = Some(format!("read-back failed: {e}")),
        },
        // sh's own "not found" line is wiped by clear_screen(), so say it ourselves
        Ok(status) if status.code() == Some(127) => {
            app.message = Some(format!("{editor_cmd}: command not found (check $VISUAL/$EDITOR)"));
        }
        Ok(status) => app.message = Some(format!("{editor_cmd} exited with {status}")),
        Err(e) => app.message = Some(format!("{editor_cmd} failed: {e}")),
    }
    let _ = std::fs::remove_file(&tmp);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `VISUAL='cp /dev/null'` must run `cp` with `/dev/null` and the cell file
    /// as separate arguments, emptying the file.
    #[test]
    fn editor_arguments_are_split_and_the_file_is_appended() {
        let tmp = std::env::temp_dir().join(format!("jotter-editor-test-{}", std::process::id()));
        std::fs::write(&tmp, "original").unwrap();
        let status = editor_command("cp /dev/null", &tmp).status().unwrap();
        let after = std::fs::read_to_string(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert!(status.success());
        assert_eq!(after, "");
    }

    /// Queued updates of one display collapse to the latest; everything
    /// else keeps its order.
    #[test]
    fn queued_display_updates_collapse_to_the_latest() {
        let update = |id: &str, n: u8| kernel::Event::UpdateDisplay {
            display_id: id.into(),
            output: serde_json::json!(n),
        };
        let mut queued = Vec::new();
        queue_kernel_event(&mut queued, update("a", 1));
        queue_kernel_event(&mut queued, kernel::Event::Clear { parent: "p".into(), wait: false });
        queue_kernel_event(&mut queued, update("b", 2));
        queue_kernel_event(&mut queued, update("a", 3));
        let seen: Vec<String> = queued
            .iter()
            .map(|e| match e {
                kernel::Event::UpdateDisplay { display_id, output } => {
                    format!("{display_id}{output}")
                }
                _ => "clear".into(),
            })
            .collect();
        assert_eq!(seen, ["clear", "b2", "a3"]);
    }
}
