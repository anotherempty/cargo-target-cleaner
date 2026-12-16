use std::collections::BTreeSet;
use std::io::{self, IsTerminal, Write};
use std::path::Path;

use console::{Key, Term, truncate_str};

use super::{CleanTarget, FilesystemId, Manual, Target};
use crate::error::Error;

#[derive(Clone, Copy, clap::Args)]
pub(crate) struct PathOptions {
    /// Show the target filesystem ID inline with each path.
    #[arg(short, long)]
    verbose: bool,
}

impl PathOptions {
    fn prefix(self, filesystem: FilesystemId) -> String {
        if self.verbose {
            format!("[FS {filesystem}] ")
        } else {
            String::new()
        }
    }
}

#[derive(Clone, Copy)]
enum View {
    List,
    Cleanup,
}

pub(super) struct Menu<'a> {
    targets: &'a [Target],
    paths: PathOptions,
    total_bytes: u64,
    cursor: usize,
    selected: BTreeSet<usize>,
}

impl Menu<'_> {
    const FOOTER_ROWS: usize = 2;
    const MIN_ROWS: u16 = 5;
    const MIN_COLUMNS: u16 = 48;
    const BYTES_PER_KIB: u64 = 1024;
    const HELP: &'static str = "↑↓ Move   Space Select   Enter Review   Esc Cancel";

    pub(super) fn measuring<T>(
        workspace: &Path,
        position: usize,
        total: usize,
        measure: impl FnOnce() -> Result<T, Error>,
    ) -> Result<T, Error> {
        let term = Term::stderr();
        if !term.is_term() {
            if position == 1 {
                tracing::info!("Measuring target sizes ({total} total)");
            }
            return measure();
        }

        let name = workspace.file_name().unwrap_or(workspace.as_os_str());
        let message = format!(
            "Measuring target {position}/{total}  {}",
            name.to_string_lossy().escape_debug()
        );
        let width = usize::from(term.size().1).saturating_sub(1);
        write!(&term, "{}", truncate_str(&message, width, "…")).map_err(Error::Output)?;
        let result = measure();
        // Clear before displaying results, prompts or a measurement error.
        term.clear_line().map_err(Error::Output)?;
        result
    }

    fn size(bytes: u64) -> String {
        if bytes < Self::BYTES_PER_KIB {
            return format!("{bytes} B");
        }
        let mut size = bytes as f64;
        for unit in ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"] {
            size /= Self::BYTES_PER_KIB as f64;
            if size < Self::BYTES_PER_KIB as f64 {
                return format!("{size:.2} {unit}");
            }
        }
        format!("{bytes} B")
    }

    pub(super) fn show(targets: &[Target], paths: PathOptions) -> Result<(), Error> {
        Self::table(targets, View::List, paths)
    }

    fn table(targets: &[Target], view: View, paths: PathOptions) -> Result<(), Error> {
        if matches!(view, View::Cleanup) && io::stdin().is_terminal() && !io::stdout().is_terminal()
        {
            Self::write_table(io::stderr().lock(), targets, view, paths)
        } else {
            Self::write_table(io::stdout().lock(), targets, view, paths)
        }
    }

    fn write_table(
        mut output: impl Write,
        targets: &[Target],
        view: View,
        paths: PathOptions,
    ) -> Result<(), Error> {
        if targets.is_empty() {
            return writeln!(
                output,
                "No registered targets. Run `cargo-target-cleaner scan` to find projects."
            )
            .map_err(Error::Output);
        }
        let heading = match view {
            View::List => "Workspace",
            View::Cleanup => "Workspace → Target",
        };
        writeln!(output, "   #          Size   {heading}").map_err(Error::Output)?;
        for (index, target) in targets.iter().enumerate() {
            write!(
                output,
                "{:>4}  {:>12}   ",
                index + 1,
                Self::size(target.bytes)
            )
            .map_err(Error::Output)?;
            let workspace = target.project.workspace();
            let prefix = paths.prefix(target.filesystem);
            match view {
                View::List if workspace.to_string_lossy().contains(char::is_control) => {
                    writeln!(output, "{prefix}{workspace:?}")
                }
                View::List => writeln!(output, "{prefix}{}", workspace.display()),
                View::Cleanup => writeln!(
                    output,
                    "{workspace:?} → {prefix}{:?}",
                    target.project.target()
                ),
            }
            .map_err(Error::Output)?;
        }
        writeln!(
            output,
            "Total size   {}",
            Self::size(Manual::total_bytes(targets.iter()))
        )
        .map_err(Error::Output)?;
        output.flush().map_err(Error::Output)
    }

    fn prompt(message: &str) -> Result<String, Error> {
        let mut stderr = io::stderr().lock();
        write!(stderr, "{message} ")
            .and_then(|()| stderr.flush())
            .map_err(Error::Output)?;
        let mut line = String::new();
        io::stdin().read_line(&mut line).map_err(Error::Input)?;
        Ok(line)
    }

    pub(super) fn confirm(targets: &[Target], paths: PathOptions) -> Result<bool, Error> {
        Self::table(targets, View::Cleanup, paths)?;
        for target in targets {
            if matches!(target.mode, CleanTarget::UntaggedWorkspace) {
                tracing::warn!(
                    "Missing CACHEDIR.TAG in {:?}. Cleanup removes every file in this directory.",
                    target.project.target()
                );
            }
        }
        let answer = Self::prompt("Remove all build artifacts in the listed targets? [y/N]")?;
        let answer = answer.trim();
        Ok(answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"))
    }

    pub(super) fn choose(targets: Vec<Target>, paths: PathOptions) -> Result<Vec<Target>, Error> {
        let mut menu = Menu {
            targets: &targets,
            paths,
            total_bytes: Manual::total_bytes(targets.iter()),
            cursor: 0,
            selected: BTreeSet::new(),
        };
        let term = Term::stdout();
        let (rows, columns) = term.size();
        if term.is_term()
            && io::stdin().is_terminal()
            && rows >= Self::MIN_ROWS
            && columns >= Self::MIN_COLUMNS
        {
            menu.interact(&term)?;
        } else {
            Self::table(&targets, View::Cleanup, paths)?;
            let line = Self::prompt(
                "Select target numbers separated by commas or spaces, or Enter to cancel.",
            )?;
            menu.select_numbers(&line)?;
        }
        let selected = menu.selected;
        Ok(targets
            .into_iter()
            .enumerate()
            .filter_map(|(index, target)| selected.contains(&index).then_some(target))
            .collect())
    }

    fn select_numbers(&mut self, line: &str) -> Result<(), Error> {
        let count = self.targets.len();
        for token in line
            .split([',', ' ', '\t', '\r', '\n'])
            .filter(|s| !s.is_empty())
        {
            let number = token
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=count).contains(n))
                .ok_or(Error::InvalidSelection { count })?;
            self.selected.insert(number - 1);
        }
        Ok(())
    }

    fn interact(&mut self, term: &Term) -> Result<(), Error> {
        loop {
            let lines = self.draw(term).map_err(Error::Output)?;
            let key = term.read_key_raw().map_err(Error::Input)?;
            term.clear_last_lines(lines).map_err(Error::Output)?;
            match key {
                Key::ArrowUp | Key::Char('k') => self.cursor = self.cursor.saturating_sub(1),
                Key::ArrowDown | Key::Char('j') if self.cursor + 1 < self.targets.len() => {
                    self.cursor += 1
                }
                Key::Char(' ') => {
                    if !self.selected.remove(&self.cursor) {
                        self.selected.insert(self.cursor);
                    }
                }
                Key::Enter => return Ok(()),
                Key::Escape | Key::CtrlC | Key::Char('q' | '\u{4}') => {
                    self.selected.clear();
                    return Ok(());
                }
                _ => {}
            }
        }
    }

    fn draw(&self, term: &Term) -> io::Result<usize> {
        let (rows, columns) = term.size();
        let width = usize::from(columns).saturating_sub(1);
        let capacity = usize::from(rows)
            .saturating_sub(Self::FOOTER_ROWS + 1)
            .max(1);
        let start = (self.cursor / capacity) * capacity;
        let mut lines = Self::FOOTER_ROWS;
        for (index, target) in self.targets.iter().enumerate().skip(start).take(capacity) {
            let pointer = if index == self.cursor { ">" } else { " " };
            let mark = if self.selected.contains(&index) {
                "x"
            } else {
                " "
            };
            let workspace = target.project.workspace();
            let name = workspace.file_name().unwrap_or(workspace.as_os_str());
            let row = format!(
                "{pointer} [{mark}] {:>12}  {name:?}  {}{:?}",
                Self::size(target.bytes),
                self.paths.prefix(target.filesystem),
                target.project.target()
            );
            term.write_line(&truncate_str(&row, width, "…"))?;
            lines += 1;
        }
        let bytes = Manual::total_bytes(
            self.selected
                .iter()
                .filter_map(|&index| self.targets.get(index)),
        );
        let status = format!(
            "Selected {} of {}   {} / {}",
            self.selected.len(),
            self.targets.len(),
            Self::size(bytes),
            Self::size(self.total_bytes)
        );
        term.write_line(&truncate_str(&status, width, "…"))?;
        term.write_line(&truncate_str(Self::HELP, width, "…"))?;
        Ok(lines)
    }
}
