//! `~/.config/jotter/config.toml`, read once at startup into a global.
//! Every field is optional; missing file means defaults.

use std::{ffi::OsStr, path::PathBuf, sync::OnceLock};

use serde::{Deserialize, Serialize};

/// The values of `editor`. An enum, so a typo such as `"neovim"` is a config
/// error instead of silently meaning the builtin editor.
#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum EditorChoice {
    Auto,
    Nvim,
    Builtin,
}

impl EditorChoice {
    /// Whether to start Neovim. `Auto` looks for `nvim` in `path`, the value
    /// of `PATH`; callers resolve this once at startup.
    pub fn wants_nvim(self, path: Option<&OsStr>) -> bool {
        match self {
            Self::Nvim => true,
            Self::Builtin => false,
            Self::Auto => {
                path.is_some_and(|p| std::env::split_paths(p).any(|d| d.join("nvim").is_file()))
            }
        }
    }
}

#[derive(Deserialize, Serialize, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    // These doc comments are the user documentation: `jotter --generate`
    // turns them into the docs site's configuration reference (markdown;
    // an empty `///` line starts a new paragraph).
    /// Images taller than this many terminal rows are scaled down to fit. `0`, the default, means
    /// no limit: an image is shown at its own size and only scaled down when it is wider than the
    /// window. Set a limit to keep tall plots from pushing the next cell off the
    /// screen. See [images and plots](/jotter/guides/outputs/#images).
    pub max_image_rows: u16,
    /// How many screen pixels one pixel of an output image's size takes. `0`, the default, picks
    /// it from your terminal's font size, so that a plot is as large next to the text as it is in
    /// JupyterLab; on a HiDPI screen that enlarges plots, and matplotlib's `retina` format keeps
    /// them sharp. Set `1` to show images pixel for pixel. See [images and
    /// plots](/jotter/guides/outputs/#images).
    pub image_scale: f32,
    /// The format matplotlib draws inline figures in, set on every Python kernel jOtter starts:
    /// `"retina"` (matplotlib's name for PNGs with twice the pixels, which stay sharp when
    /// enlarged, on any screen), `"png"` or `"svg"`. Empty, the default, leaves the kernel's own
    /// setting alone. `"retina"` makes saved notebooks larger. It is the same as running `%config
    /// InlineBackend.figure_format = "retina"` in a cell. See
    /// [images](/jotter/guides/outputs/#images).
    pub figure_format: String,
    /// Display math taller than this many terminal rows is scaled down to fit: `$$…$$` in
    /// markdown, latex cells, and LaTeX outputs such as SymPy's. Inline `$…$` math always takes
    /// one row. See [math](/jotter/guides/math/).
    pub max_math_rows: u16,
    /// Outputs taller than this many rows are shown in a scrollable viewport instead of in full.
    /// Scroll it with `[` and `]` or the mouse wheel; `:rows 30` changes the limit until you quit.
    /// See [long outputs](/jotter/guides/outputs/#long-outputs).
    pub max_output_rows: usize,
    /// How often, in seconds, jOtter writes an autosave when there are unsaved changes. Autosaves
    /// go to `~/.local/state/jotter/autosave/`, never next to the notebook; see [data
    /// safety](/jotter/guides/data-safety/#autosave-and-recovery). Values below 1 count as 1.
    pub autosave_secs: u64,
    /// The syntax-highlighting theme for code cells and fenced code in markdown. One of
    /// `base16-ocean.dark`, `base16-ocean.light`, `base16-eighties.dark`, `base16-mocha.dark`,
    /// `InspiredGitHub`, `Solarized (dark)` or `Solarized (light)`.
    ///
    /// On a light terminal background, use `base16-ocean.light`, `InspiredGitHub` or `Solarized
    /// (light)`. See them all in the [theme gallery](/jotter/reference/themes/).
    pub theme: String,
    /// The cell editor. `"auto"`, the default, uses an embedded Neovim with your config and
    /// plugins when `nvim` is on your `PATH`, and jOtter's own vim-style editor otherwise.
    /// `"nvim"` asks for Neovim and says so in the status line when it can't start. `"builtin"`
    /// always uses jOtter's own editor.
    ///
    /// If Neovim fails to start or crashes, jOtter falls back to the builtin editor for the rest
    /// of the session. See [embedded Neovim](/jotter/guides/neovim/).
    pub editor: EditorChoice,
    /// When Neovim is the cell editor: load your Neovim config and plugins. jOtter sets
    /// `g:jotter = 1` before your config runs, so you can skip plugins that make no sense inside a
    /// cell. Set to `false` for a clean Neovim (`-u NONE`).
    pub nvim_user_config: bool,
    /// Python kernels: use IPython's Jedi completer for every completion. Jedi completes names
    /// from code that hasn't run yet, but is slow. When `false`, jOtter uses IPython's fast
    /// completer and asks Jedi only when the fast one finds nothing; see
    /// [completion](/jotter/guides/completion/#where-completions-come-from-python).
    pub jedi: bool,
    /// Open completion automatically when you type `.` after a name. When `false`, completion
    /// opens only with `Tab`.
    pub complete_on_dot: bool,
    /// Show the signature of the function you are calling, in a popup under the line, with the
    /// argument you are typing highlighted. It opens when you type `(` after a name and follows
    /// the cursor through the call. The kernel only knows functions that exist, so a function from
    /// a cell that hasn't run shows nothing. See
    /// [completion](/jotter/guides/completion/#signature-help).
    pub signature_help: bool,
    /// Show plots in your terminal's colours: a figure's white background becomes the terminal
    /// background and black text and axes become the terminal foreground, while coloured lines
    /// keep their hue. Only the display changes; the notebook, its saved outputs and files written
    /// with `savefig` keep their original colours. It applies to images with a large white
    /// background and no transparency, and to the white frame around a picture, so photos and
    /// figures you styled yourself are left alone.
    /// See [outputs](/jotter/guides/outputs/#plots-in-your-terminals-colours).
    pub recolor_plots: bool,
    /// The command that formats a code cell with `f` (or every code cell with `F`). It gets the
    /// cell's source on standard input and must print the formatted source on standard output. It
    /// runs through `sh` in the notebook's directory, so pipelines such as `isort - | black -q -`
    /// work and your project's formatter settings (`pyproject.toml`, `ruff.toml`) apply. If it
    /// fails, for example on a syntax error, the cell is left as it was. See
    /// [formatting](/jotter/guides/formatting/) for commands for other formatters and languages.
    pub formatter: String,
    /// Format every code cell with `formatter` each time you save with `w`, `W` or `:w`. Autosaves
    /// don't format.
    pub format_on_save: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_image_rows: 0,
            image_scale: 0.0,
            figure_format: String::new(),
            max_math_rows: 4,
            max_output_rows: 15,
            autosave_secs: 30,
            theme: "base16-ocean.dark".into(),
            editor: EditorChoice::Auto,
            nvim_user_config: true,
            jedi: false,
            complete_on_dot: true,
            signature_help: true,
            recolor_plots: true,
            formatter: "ruff format -".into(),
            format_on_save: false,
        }
    }
}

static CONFIG: OnceLock<Config> = OnceLock::new();

pub fn get() -> &'static Config {
    // unit tests never load a file: pin them to the builtin editor, so they
    // don't depend on whether nvim is installed
    #[cfg(test)]
    let default = || Config { editor: EditorChoice::Builtin, ..Config::default() };
    #[cfg(not(test))]
    let default = Config::default;
    CONFIG.get_or_init(default)
}

pub fn path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|d| d.join("jotter/config.toml"))
}

/// `$XDG_STATE_HOME/jotter` (default `~/.local/state/jotter`): autosaves.
pub fn state_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|d| d.join("jotter"))
}

/// Load the config file (once, before `get`). Returns a user-facing warning
/// if the file exists but is invalid; defaults apply either way.
pub fn init() -> Option<String> {
    let path = path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    match toml::from_str(&text) {
        Ok(c) => {
            let _ = CONFIG.set(c);
            None
        }
        Err(e) => Some(format!("config ignored ({}): {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_config_parses_and_unknown_keys_error() {
        let c: Config = toml::from_str("max_output_rows = 30").unwrap();
        assert_eq!(c.max_output_rows, 30);
        assert_eq!(c.max_image_rows, 0); // default kept
        assert!(toml::from_str::<Config>("max_outpt_rows = 30").is_err()); // typo caught
    }

    #[test]
    fn editor_is_auto_by_default_and_a_typo_is_an_error() {
        assert_eq!(Config::default().editor, EditorChoice::Auto);
        let c: Config = toml::from_str(r#"editor = "nvim""#).unwrap();
        assert_eq!(c.editor, EditorChoice::Nvim);
        let err = toml::from_str::<Config>(r#"editor = "neovim""#).unwrap_err().to_string();
        assert!(err.contains("neovim") && err.contains("builtin"), "{err}");
    }

    /// `auto` in both directions: `nvim` on `PATH` means Neovim, none means builtin.
    #[test]
    fn auto_uses_nvim_only_when_it_is_on_path() {
        let dir = std::env::temp_dir().join(format!("jotter-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("nvim"), "").unwrap();
        let with = std::env::join_paths([std::env::temp_dir().join("no-such-dir"), dir.clone()]);
        let with = with.unwrap();
        assert!(EditorChoice::Auto.wants_nvim(Some(&with)));
        assert!(!EditorChoice::Auto.wants_nvim(Some(OsStr::new(""))));
        assert!(!EditorChoice::Auto.wants_nvim(None));
        assert!(EditorChoice::Nvim.wants_nvim(None));
        assert!(!EditorChoice::Builtin.wants_nvim(Some(&with)));
        std::fs::remove_dir_all(&dir).ok();
    }
}
