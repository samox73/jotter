//! Runtime traceback markers for the active code cell.

use serde_json::Value;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiagSeverity {
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    /// 0-based logical line index inside the cell source.
    pub line: usize,
    pub severity: DiagSeverity,
    pub message: String,
}

/// Strip ANSI CSI escape sequences cleanly.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for n in chars.by_ref() {
                if n.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Extract the 1-based line number from an IPython traceback / error message.
fn parse_traceback_line(tb: &str, evalue: &str) -> Option<usize> {
    let find_line_num = |s: &str| -> Option<usize> {
        let rest = s.split("line ").nth(1)?;
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        digits.parse::<usize>().ok().filter(|&n| n >= 1)
    };
    let clean = strip_ansi(tb);
    // Prefer the frame inside this notebook cell (`Cell In[...]`, `<ipython-input-...>`, `<string>`).
    for l in clean.lines().rev() {
        if (l.contains("Cell In[")
            || l.contains("Input In [")
            || l.contains("<ipython-input-")
            || l.contains("File \"<string>\""))
            && let Some(n) = find_line_num(l)
        {
            return Some(n);
        }
    }
    for l in clean.lines() {
        if l.trim_start().starts_with("File ")
            && let Some(n) = find_line_num(l)
        {
            return Some(n);
        }
    }
    find_line_num(evalue)
}

/// Runtime error diagnostics from the cell's stored/live `error` outputs.
pub fn runtime_error_diagnostics(cell: &crate::notebook::Cell) -> Vec<Diagnostic> {
    if cell.cell_type != "code" {
        return Vec::new();
    }
    let line_count = cell.source.split('\n').count().max(1);
    let mut out = Vec::new();
    let Some(outputs) = &cell.outputs else {
        return out;
    };
    for o in outputs {
        if o["output_type"].as_str() != Some("error") {
            continue;
        }
        let ename = o["ename"].as_str().unwrap_or("").trim();
        let evalue = o["evalue"].as_str().unwrap_or("").trim();
        let tb = match &o["traceback"] {
            Value::Array(arr) => {
                arr.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("\n")
            }
            Value::String(s) => s.clone(),
            _ => String::new(),
        };
        let line = parse_traceback_line(&tb, evalue)
            .map_or(0, |n| n.saturating_sub(1).min(line_count.saturating_sub(1)));
        let raw_msg = match (ename.is_empty(), evalue.is_empty()) {
            (false, false) => format!("{ename}: {evalue}"),
            (false, true) => ename.to_string(),
            (true, false) => evalue.to_string(),
            (true, true) => "execution error".to_string(),
        };
        let message = raw_msg.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push(Diagnostic { line, severity: DiagSeverity::Error, message });
    }
    out
}

impl App {
    /// Traceback diagnostics for `cell_idx` when it is the active cell and not in Insert mode.
    pub fn cell_diagnostics(&self, cell_idx: usize) -> Vec<Diagnostic> {
        if cell_idx != self.selected {
            return Vec::new();
        }
        if self.editor.as_ref().is_some_and(|e| e.mode() == ModeKind::Insert) {
            return Vec::new();
        }
        let Some(cell) = self.notebook.cells.get(cell_idx) else {
            return Vec::new();
        };
        runtime_error_diagnostics(cell)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_runtime_traceback_line_and_message() {
        let cell = crate::notebook::Cell {
            cell_type: "code".into(),
            source: "a = 1\nb = unknown_var\nc = 3".into(),
            outputs: Some(vec![serde_json::json!({
                "output_type": "error",
                "ename": "NameError",
                "evalue": "name 'unknown_var' is not defined",
                "traceback": [
                    "\u{1b}[0;31m---------------------------------------------------------------------------\u{1b}[0m",
                    "\u{1b}[0;31mNameError\u{1b}[0m                                 Traceback (most recent call last)",
                    "Cell \u{1b}[0;32mIn[4], line 2\u{1b}[0m\n\u{1b}[1;32m      1\u{1b}[0m a = 1\n\u{1b}[0;32m----> 2\u{1b}[0m b = unknown_var\n",
                    "\u{1b}[0;31mNameError\u{1b}[0m: name 'unknown_var' is not defined"
                ]
            })]),
            extra: Default::default(),
        };
        let diags = runtime_error_diagnostics(&cell);
        assert_eq!(
            diags,
            vec![Diagnostic {
                line: 1,
                severity: DiagSeverity::Error,
                message: "NameError: name 'unknown_var' is not defined".into(),
            }]
        );
    }

    #[test]
    fn traceback_markers_only_show_on_active_non_insert_cell() {
        let mut app = super::super::tests::one_cell_app("diag");
        app.notebook.cells[0].source = "x = 1\ny = boom".into();
        app.notebook.cells[0].outputs = Some(vec![serde_json::json!({
            "output_type": "error",
            "ename": "NameError",
            "evalue": "name 'boom' is not defined",
            "traceback": ["Cell In[1], line 2"]
        })]);
        assert_eq!(app.cell_diagnostics(0).len(), 1);
        assert!(app.cell_diagnostics(1).is_empty());

        app.open_editor(true);
        assert!(app.cell_diagnostics(0).is_empty(), "hidden in Insert mode");
        app.leave_editor(false);
        assert_eq!(app.cell_diagnostics(0).len(), 1);
    }
}
