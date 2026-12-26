use std::io::{self, Stdout};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Tabs, Wrap};
use ratatui::{Frame, Terminal};

use crate::community::list_local_recipes;
use crate::doctor::{CheckStatus, DoctorReport, run_doctor};
use crate::engine::catalog::{CatalogEntry, list_catalog};
use crate::engine::{
    D3dMetalEngine, DxmtEngine, WineEngine, list_d3dmetal_engines, list_dxmt_engines,
    list_wine_engines,
};
use crate::error::{PhotonError, Result};
use crate::paths::{PathMode, PhotonPaths};
use crate::prefix::init_recipe_prefix_with_deps;
use crate::prefix::snapshot::{
    SnapshotMetadata, create_snapshot, list_snapshots, remove_snapshot, restore_snapshot,
};
use crate::recipe::Recipe;
use crate::runner::{RunOptions, RunResult, install_signal_handler, run_recipe};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Recipes,
    Engines,
    Snapshots,
    Doctor,
}

impl Tab {
    const ALL: [Tab; 4] = [Tab::Recipes, Tab::Engines, Tab::Snapshots, Tab::Doctor];

    fn title(self) -> &'static str {
        match self {
            Self::Recipes => "1: Recipes",
            Self::Engines => "2: Engines",
            Self::Snapshots => "3: Snapshots",
            Self::Doctor => "4: Doctor",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Recipes => 0,
            Self::Engines => 1,
            Self::Snapshots => 2,
            Self::Doctor => 3,
        }
    }

    fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum HudOverride {
    #[default]
    Auto,
    On,
    Off,
}

impl HudOverride {
    fn cycle(self) -> Self {
        match self {
            Self::Auto => Self::On,
            Self::On => Self::Off,
            Self::Off => Self::Auto,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    fn to_opt_bool(self) -> Option<bool> {
        match self {
            Self::Auto => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConfirmAction {
    RestoreSnapshot { game_id: String, snapshot_id: String },
    DeleteSnapshot { game_id: String, snapshot_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TuiAction {
    None,
    Quit,
    Refresh,
    RefreshSnapshots,
    Init { path: PathBuf },
    Run { path: PathBuf, hud: Option<bool> },
    CreateSnapshot { game_id: String },
    RestoreSnapshot { game_id: String, snapshot_id: String },
    DeleteSnapshot { game_id: String, snapshot_id: String },
}

#[derive(Debug, Clone)]
struct AppState {
    path_label: String,
    tab: Tab,
    recipes: Vec<(PathBuf, Recipe)>,
    recipe_idx: usize,
    wines: Vec<WineEngine>,
    dxmts: Vec<DxmtEngine>,
    d3dmetals: Vec<D3dMetalEngine>,
    catalog: Vec<&'static CatalogEntry>,
    snapshots: Vec<SnapshotMetadata>,
    snapshot_idx: usize,
    doctor: DoctorReport,
    hud_override: HudOverride,
    status: String,
    show_help: bool,
    pending_confirm: Option<ConfirmAction>,
    should_quit: bool,
}

impl AppState {
    fn empty(path_label: String) -> Self {
        Self {
            path_label,
            tab: Tab::Recipes,
            recipes: Vec::new(),
            recipe_idx: 0,
            wines: Vec::new(),
            dxmts: Vec::new(),
            d3dmetals: Vec::new(),
            catalog: list_catalog(None),
            snapshots: Vec::new(),
            snapshot_idx: 0,
            doctor: DoctorReport::default(),
            hud_override: HudOverride::Auto,
            status: "Ready. Press ? for keybindings.".to_string(),
            show_help: false,
            pending_confirm: None,
            should_quit: false,
        }
    }

    fn load(paths: &PhotonPaths) -> Self {
        let mode_label = match &paths.mode {
            PathMode::PhotonHome(p) => format!("PHOTON_HOME={}", p.display()),
            PathMode::Xdg => format!("XDG={}", paths.data_dir.display()),
        };
        let mut state = Self::empty(mode_label);
        state.refresh(paths);
        state
    }

    fn refresh(&mut self, paths: &PhotonPaths) {
        let mut warnings = Vec::new();

        match list_local_recipes(paths) {
            Ok(list) => self.recipes = list,
            Err(err) => warnings.push(format!("recipes: {err}")),
        }
        clamp_index(&mut self.recipe_idx, self.recipes.len());

        match list_wine_engines(paths) {
            Ok(list) => self.wines = list,
            Err(err) => warnings.push(format!("wine: {err}")),
        }
        match list_dxmt_engines(paths) {
            Ok(list) => self.dxmts = list,
            Err(err) => warnings.push(format!("dxmt: {err}")),
        }
        match list_d3dmetal_engines(paths) {
            Ok(list) => self.d3dmetals = list,
            Err(err) => warnings.push(format!("d3dmetal: {err}")),
        }

        self.refresh_snapshots(paths, &mut warnings);
        self.doctor = run_doctor(paths);

        if warnings.is_empty() {
            self.status = format!(
                "Loaded {} recipe(s), {} wine, {} dxmt, {} d3dmetal, {} snapshot(s).",
                self.recipes.len(),
                self.wines.len(),
                self.dxmts.len(),
                self.d3dmetals.len(),
                self.snapshots.len()
            );
        } else {
            self.status = format!("Refresh warnings: {}", warnings.join("; "));
        }
    }

    fn refresh_snapshots(&mut self, paths: &PhotonPaths, warnings: &mut Vec<String>) {
        if let Some((_, recipe)) = self.selected_recipe() {
            match list_snapshots(paths, &recipe.game.id) {
                Ok(snaps) => self.snapshots = snaps,
                Err(err) => {
                    self.snapshots.clear();
                    warnings.push(format!("snapshots: {err}"));
                }
            }
        } else {
            self.snapshots.clear();
        }
        clamp_index(&mut self.snapshot_idx, self.snapshots.len());
    }

    fn selected_recipe(&self) -> Option<&(PathBuf, Recipe)> {
        self.recipes.get(self.recipe_idx)
    }

    fn selected_snapshot(&self) -> Option<&SnapshotMetadata> {
        self.snapshots.get(self.snapshot_idx)
    }

    fn handle_key(&mut self, key: KeyEvent) -> TuiAction {
        if key.kind == KeyEventKind::Release {
            return TuiAction::None;
        }

        // Ctrl-C always cancels confirmation or quits — never triggers snapshot creation.
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            if self.pending_confirm.take().is_some() {
                self.status = "Cancelled.".to_string();
                return TuiAction::None;
            }
            self.should_quit = true;
            return TuiAction::Quit;
        }

        // Confirmation prompt intercepts all keys first so destructive actions never run silently.
        if let Some(confirm) = self.pending_confirm.take() {
            if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                return match confirm {
                    ConfirmAction::RestoreSnapshot {
                        game_id,
                        snapshot_id,
                    } => {
                        self.status = format!("Restoring snapshot {game_id}/{snapshot_id}...");
                        TuiAction::RestoreSnapshot {
                            game_id,
                            snapshot_id,
                        }
                    }
                    ConfirmAction::DeleteSnapshot {
                        game_id,
                        snapshot_id,
                    } => {
                        self.status = format!("Deleting snapshot {game_id}/{snapshot_id}...");
                        TuiAction::DeleteSnapshot {
                            game_id,
                            snapshot_id,
                        }
                    }
                };
            }
            self.status = "Cancelled.".to_string();
            return TuiAction::None;
        }

        // Global shortcuts
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.should_quit = true;
                return TuiAction::Quit;
            }
            KeyCode::Char('?') => {
                self.show_help = !self.show_help;
                return TuiAction::None;
            }
            KeyCode::Tab => {
                self.tab = self.tab.next();
                return if self.tab == Tab::Snapshots {
                    TuiAction::RefreshSnapshots
                } else {
                    TuiAction::None
                };
            }
            KeyCode::BackTab => {
                self.tab = self.tab.prev();
                return if self.tab == Tab::Snapshots {
                    TuiAction::RefreshSnapshots
                } else {
                    TuiAction::None
                };
            }
            KeyCode::Char('1') => {
                self.tab = Tab::Recipes;
                return TuiAction::None;
            }
            KeyCode::Char('2') => {
                self.tab = Tab::Engines;
                return TuiAction::None;
            }
            KeyCode::Char('3') => {
                self.tab = Tab::Snapshots;
                return TuiAction::RefreshSnapshots;
            }
            KeyCode::Char('4') => {
                self.tab = Tab::Doctor;
                return TuiAction::None;
            }
            KeyCode::Char('R') => {
                return TuiAction::Refresh;
            }
            _ => {}
        }

        // Tab-specific shortcuts
        match self.tab {
            Tab::Recipes => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.recipe_idx > 0 {
                        self.recipe_idx -= 1;
                        return TuiAction::RefreshSnapshots;
                    }
                    TuiAction::None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.recipe_idx + 1 < self.recipes.len() {
                        self.recipe_idx += 1;
                        return TuiAction::RefreshSnapshots;
                    }
                    TuiAction::None
                }
                KeyCode::Char('h') => {
                    self.hud_override = self.hud_override.cycle();
                    self.status = format!("HUD override: {}", self.hud_override.label());
                    TuiAction::None
                }
                KeyCode::Char('i') => {
                    if let Some((path, recipe)) = self.selected_recipe() {
                        let path = path.clone();
                        let game_id = recipe.game.id.clone();
                        self.status = format!("Initializing prefix for '{game_id}'...");
                        TuiAction::Init { path }
                    } else {
                        self.status = "No recipe selected.".to_string();
                        TuiAction::None
                    }
                }
                KeyCode::Char('r') | KeyCode::Enter => {
                    if let Some((path, recipe)) = self.selected_recipe() {
                        let path = path.clone();
                        let game_id = recipe.game.id.clone();
                        self.status = format!("Launching '{game_id}'...");
                        TuiAction::Run {
                            path,
                            hud: self.hud_override.to_opt_bool(),
                        }
                    } else {
                        self.status = "No recipe selected.".to_string();
                        TuiAction::None
                    }
                }
                KeyCode::Char('s') => {
                    if let Some((_, recipe)) = self.selected_recipe() {
                        let game_id = recipe.game.id.clone();
                        self.status = format!("Creating snapshot for '{game_id}'...");
                        TuiAction::CreateSnapshot { game_id }
                    } else {
                        self.status = "No recipe selected.".to_string();
                        TuiAction::None
                    }
                }
                KeyCode::Char('d') => {
                    self.tab = Tab::Snapshots;
                    TuiAction::RefreshSnapshots
                }
                _ => TuiAction::None,
            },
            Tab::Snapshots => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    if self.snapshot_idx > 0 {
                        self.snapshot_idx -= 1;
                    }
                    TuiAction::None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if self.snapshot_idx + 1 < self.snapshots.len() {
                        self.snapshot_idx += 1;
                    }
                    TuiAction::None
                }
                KeyCode::Char('c') => {
                    if let Some((_, recipe)) = self.selected_recipe() {
                        let game_id = recipe.game.id.clone();
                        self.status = format!("Creating snapshot for '{game_id}'...");
                        TuiAction::CreateSnapshot { game_id }
                    } else {
                        self.status = "Select a recipe first on tab 1.".to_string();
                        TuiAction::None
                    }
                }
                KeyCode::Enter | KeyCode::Char('r') => self.prompt_restore_snapshot(),
                KeyCode::Char('x') => self.prompt_delete_snapshot(),
                _ => TuiAction::None,
            },
            Tab::Engines | Tab::Doctor => TuiAction::None,
        }
    }

    fn prompt_restore_snapshot(&mut self) -> TuiAction {
        if let Some(snap) = self.selected_snapshot() {
            let game_id = snap.game_id.clone();
            let snapshot_id = snap.id.clone();
            self.status = format!(
                "Restore snapshot '{game_id}/{snapshot_id}'? Press 'y' to confirm, any other key to cancel."
            );
            self.pending_confirm = Some(ConfirmAction::RestoreSnapshot {
                game_id,
                snapshot_id,
            });
        } else {
            self.status = "No snapshot selected.".to_string();
        }
        TuiAction::None
    }

    fn prompt_delete_snapshot(&mut self) -> TuiAction {
        if let Some(snap) = self.selected_snapshot() {
            let game_id = snap.game_id.clone();
            let snapshot_id = snap.id.clone();
            self.status = format!(
                "Delete snapshot '{game_id}/{snapshot_id}'? Press 'y' to confirm, any other key to cancel."
            );
            self.pending_confirm = Some(ConfirmAction::DeleteSnapshot {
                game_id,
                snapshot_id,
            });
        } else {
            self.status = "No snapshot selected.".to_string();
        }
        TuiAction::None
    }
}

fn clamp_index(idx: &mut usize, len: usize) {
    if len == 0 {
        *idx = 0;
    } else if *idx >= len {
        *idx = len - 1;
    }
}

/// Pure rendering function — testable deterministically with `ratatui::backend::TestBackend`.
fn draw_ui(frame: &mut Frame<'_>, state: &AppState) {
    let footer_height = if state.show_help { 4 } else { 2 };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(footer_height),
        ])
        .split(frame.area());

    let titles: Vec<Line<'_>> = Tab::ALL
        .iter()
        .map(|t| Line::from(t.title()))
        .collect();
    let tabs = Tabs::new(titles)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Photon  [{}] ", state.path_label)),
        )
        .select(state.tab.index())
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    frame.render_widget(tabs, chunks[0]);

    match state.tab {
        Tab::Recipes => draw_recipes(frame, chunks[1], state),
        Tab::Engines => draw_engines(frame, chunks[1], state),
        Tab::Snapshots => draw_snapshots(frame, chunks[1], state),
        Tab::Doctor => draw_doctor(frame, chunks[1], state),
    }

    let status_style = if state.pending_confirm.is_some() {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::White)
    };
    let mut footer_lines = vec![Line::from(Span::styled(
        format!(" {} ", state.status),
        status_style,
    ))];
    if state.show_help {
        footer_lines.push(Line::from(
            " Global: [1-4/Tab] Switch tab  [R] Refresh  [?] Help  [q/Esc] Quit",
        ));
        footer_lines.push(Line::from(
            " Recipes: [j/k] Select  [h] HUD  [i] Init (skip deps)  [r/Enter] Run  [s] Snapshot  [d] Snapshots",
        ));
        footer_lines.push(Line::from(
            " Snapshots: [j/k] Select  [c] Create  [Enter/r] Restore (y)  [x] Delete (y)  [R] Refresh",
        ));
    } else {
        match state.tab {
            Tab::Recipes => {
                footer_lines.push(Line::from(format!(
                    " HUD: {} | [j/k] Move  [Enter/r] Run  [h] HUD  [i] Init(no-deps)  [s] Snap  [d] Snaps  [R] Refresh  [?] Help  [q] Quit",
                    state.hud_override.label()
                )));
            }
            Tab::Snapshots => {
                footer_lines.push(Line::from(
                    " [j/k] Move  [c] Create  [Enter/r] Restore (y)  [x] Delete (y)  [R] Refresh  [?] Help  [q] Quit",
                ));
            }
            Tab::Engines | Tab::Doctor => {
                footer_lines.push(Line::from(
                    " [1-4/Tab] Switch tab  [R] Refresh  [?] Help  [q] Quit",
                ));
            }
        }
    }
    let footer = Paragraph::new(footer_lines).wrap(Wrap { trim: false });
    frame.render_widget(footer, chunks[2]);
}

fn draw_recipes(frame: &mut Frame<'_>, area: ratatui::layout::Rect, state: &AppState) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" Local Recipes ({}) ", state.recipes.len()));

    if state.recipes.is_empty() {
        let empty = Paragraph::new(
            "No local recipes found.\nUse `photon recipe sync` and `photon recipe apply <id> --game-dir <dir>`.",
        )
        .block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem<'_>> = state
        .recipes
        .iter()
        .map(|(_, r)| {
            let ver = r
                .graphics
                .version
                .as_deref()
                .map(|v| format!("({v})"))
                .unwrap_or_default();
            let backend_col = format!("{}{}", r.graphics.backend.as_str(), ver);
            let line = format!(
                "{:<24}  wine={:<18}  backend={:<14}  arch={}",
                r.game.id,
                r.engine.wine,
                backend_col,
                r.prefix.arch.as_str()
            );
            ListItem::new(line)
        })
        .collect();

    let mut list_state = ListState::default();
    list_state.select(Some(state.recipe_idx));
    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn draw_engines(frame: &mut Frame<'_>, area: ratatui::layout::Rect, state: &AppState) {
    let mut lines = Vec::new();
    lines.push(Line::from(Span::styled(
        "Installed Wine Engines:",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    if state.wines.is_empty() {
        lines.push(Line::from("  (none)"));
    } else {
        for w in &state.wines {
            lines.push(Line::from(format!(
                "  wine      {:<20} msync={} esync={} metal_view={} wow64={}",
                w.id, w.supports_msync, w.supports_esync, w.supports_dxmt_metal_view, w.supports_wow64
            )));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Installed DXMT Backends:",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    if state.dxmts.is_empty() {
        lines.push(Line::from("  (none)"));
    } else {
        for d in &state.dxmts {
            lines.push(Line::from(format!(
                "  dxmt      {:<20} 64bit={} 32bit={}",
                d.id, d.supports_64bit, d.supports_32bit
            )));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Imported External D3DMetal (GPTK):",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    if state.d3dmetals.is_empty() {
        lines.push(Line::from("  (none — use `photon engine import d3dmetal --id <id> --path <gptk>`)"));
    } else {
        for m in &state.d3dmetals {
            let status = if m.external_available() {
                "mounted"
            } else {
                "UNMOUNTED"
            };
            lines.push(Line::from(format!(
                "  d3dmetal  {:<20} status={} source={}",
                m.id,
                status,
                m.source_path.display()
            )));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Verified Catalog:",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    for entry in &state.catalog {
        lines.push(Line::from(format!(
            "  catalog   {:<8} {:<20} {}",
            entry.kind.as_str(),
            entry.id,
            entry.description
        )));
    }

    let para = Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL).title(" Engines "))
        .wrap(Wrap { trim: false });
    frame.render_widget(para, area);
}

fn draw_snapshots(frame: &mut Frame<'_>, area: ratatui::layout::Rect, state: &AppState) {
    let game_label = state
        .selected_recipe()
        .map(|(_, r)| r.game.id.as_str())
        .unwrap_or("(none)");
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" Snapshots for {game_label} ({}) ", state.snapshots.len()));

    if state.snapshots.is_empty() {
        let empty = Paragraph::new("No snapshots found. Press 'c' to create one.").block(block);
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem<'_>> = state
        .snapshots
        .iter()
        .map(|s| {
            let note = s.note.as_deref().unwrap_or("");
            ListItem::new(format!(
                "{:<24} created={} wine={} backend={} arch={} {note}",
                s.id,
                s.created_at_unix,
                s.prefix.wine_id,
                s.prefix.backend,
                s.prefix.arch.as_str()
            ))
        })
        .collect();

    let mut list_state = ListState::default();
    list_state.select(Some(state.snapshot_idx));
    let list = List::new(items)
        .block(block)
        .highlight_style(
            Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    frame.render_stateful_widget(list, area, &mut list_state);
}

fn draw_doctor(frame: &mut Frame<'_>, area: ratatui::layout::Rect, state: &AppState) {
    let lines: Vec<Line<'_>> = state
        .doctor
        .checks
        .iter()
        .map(|c| {
            let color = match c.status {
                CheckStatus::Pass => Color::Green,
                CheckStatus::Warn => Color::Yellow,
                CheckStatus::Fail => Color::Red,
            };
            Line::from(vec![
                Span::styled(
                    format!("[{}] ", c.status.label()),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!("{}: {}", c.name, c.detail)),
            ])
        })
        .collect();

    let para = Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL).title(" Doctor "))
        .wrap(Wrap { trim: false });
    frame.render_widget(para, area);
}

/// Drop-safe RAII guard ensuring raw mode and alternate screen are always restored.
struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().map_err(|source| PhotonError::Io {
            path: PathBuf::from("terminal"),
            source,
        })?;
        if let Err(source) = execute!(io::stdout(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(PhotonError::Io {
                path: PathBuf::from("terminal"),
                source,
            });
        }
        Ok(Self { active: true })
    }

    fn suspend_and_run<F, R>(&mut self, f: F) -> Result<R>
    where
        F: FnOnce() -> R,
    {
        if self.active {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), crossterm::cursor::Show, LeaveAlternateScreen);
            self.active = false;
        }
        let outcome = f();
        enable_raw_mode().map_err(|source| PhotonError::Io {
            path: PathBuf::from("terminal"),
            source,
        })?;
        if let Err(source) = execute!(io::stdout(), EnterAlternateScreen, crossterm::cursor::Hide) {
            let _ = disable_raw_mode();
            return Err(PhotonError::Io {
                path: PathBuf::from("terminal"),
                source,
            });
        }
        self.active = true;
        Ok(outcome)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), crossterm::cursor::Show, LeaveAlternateScreen);
        }
    }
}

pub(crate) fn run_tui(paths: &PhotonPaths) -> Result<()> {
    let signal_flag = install_signal_handler();
    signal_flag.store(false, Ordering::SeqCst);

    let mut guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).map_err(|source| PhotonError::Io {
        path: PathBuf::from("terminal"),
        source,
    })?;

    let mut state = AppState::load(paths);

    while !state.should_quit {
        if signal_flag.load(Ordering::SeqCst) {
            state.should_quit = true;
            break;
        }

        terminal
            .draw(|f| draw_ui(f, &state))
            .map_err(|source| PhotonError::Io {
                path: PathBuf::from("terminal"),
                source,
            })?;

        if event::poll(Duration::from_millis(200)).map_err(|source| PhotonError::Io {
            path: PathBuf::from("terminal"),
            source,
        })?
            && let Event::Key(key) = event::read().map_err(|source| PhotonError::Io {
                path: PathBuf::from("terminal"),
                source,
            })?
        {
            let action = state.handle_key(key);
            execute_tui_action(
                paths,
                &mut guard,
                &mut terminal,
                &mut state,
                &signal_flag,
                action,
            )?;
        }
    }

    Ok(())
}

fn execute_tui_action(
    paths: &PhotonPaths,
    guard: &mut TerminalGuard,
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    state: &mut AppState,
    signal_flag: &AtomicBool,
    action: TuiAction,
) -> Result<()> {
    match action {
        TuiAction::None | TuiAction::Quit => Ok(()),
        TuiAction::Refresh => {
            state.refresh(paths);
            Ok(())
        }
        TuiAction::RefreshSnapshots => {
            let mut warnings = Vec::new();
            state.refresh_snapshots(paths, &mut warnings);
            if !warnings.is_empty() {
                state.status = format!("Snapshot warnings: {}", warnings.join("; "));
            }
            Ok(())
        }
        TuiAction::Init { path } => {
            match Recipe::from_file(&path).and_then(|r| {
                let deps = r.prefix.deps.clone();
                init_recipe_prefix_with_deps(paths, &r, true).map(|s| (s, deps))
            }) {
                Ok((s, deps)) => {
                    state.refresh(paths);
                    let mut msg = format!(
                        "Initialized '{}' (pfx={})",
                        s.game_id,
                        s.prefix_dir.display()
                    );
                    if !deps.is_empty() {
                        msg.push_str(&format!(
                            " (deps skipped; run: photon prefix deps install {} {})",
                            s.game_id,
                            deps.join(" ")
                        ));
                    }
                    state.status = msg;
                }
                Err(err) => {
                    state.status = format!("Init failed: {err}");
                }
            }
            Ok(())
        }
        TuiAction::Run { path, hud } => {
            let run_res = guard.suspend_and_run(|| {
                let recipe = Recipe::from_file(&path)?;
                run_recipe(
                    paths,
                    &recipe,
                    RunOptions {
                        hud,
                        ..Default::default()
                    },
                )
            })?;
            // Reset signal flag after child exits so interrupting a game returns to the TUI.
            signal_flag.store(false, Ordering::SeqCst);
            let _ = terminal.clear();
            state.status = format_run_status(&run_res);
            state.refresh(paths);
            Ok(())
        }
        TuiAction::CreateSnapshot { game_id } => {
            match create_snapshot(paths, &game_id, None, Some("tui")) {
                Ok(meta) => {
                    state.refresh(paths);
                    state.status = format!("Created snapshot {}/{}", meta.game_id, meta.id);
                }
                Err(err) => state.status = format!("Snapshot failed: {err}"),
            }
            Ok(())
        }
        TuiAction::RestoreSnapshot {
            game_id,
            snapshot_id,
        } => {
            match restore_snapshot(paths, &game_id, &snapshot_id) {
                Ok(meta) => {
                    state.refresh(paths);
                    state.status = format!("Restored snapshot {}/{}", meta.game_id, meta.id);
                }
                Err(err) => state.status = format!("Restore failed: {err}"),
            }
            Ok(())
        }
        TuiAction::DeleteSnapshot {
            game_id,
            snapshot_id,
        } => {
            match remove_snapshot(paths, &game_id, &snapshot_id) {
                Ok(()) => {
                    state.refresh(paths);
                    state.status = format!("Deleted snapshot {game_id}/{snapshot_id}");
                }
                Err(err) => state.status = format!("Delete failed: {err}"),
            }
            Ok(())
        }
    }
}

fn format_run_status(run_res: &Result<RunResult>) -> String {
    match run_res {
        Ok(res) if res.interrupted => {
            let shared_note = if res.detached {
                ", shared prefix still running"
            } else {
                ""
            };
            format!(
                "Interrupted (exit {}{shared_note}, log={})",
                res.exit_code,
                res.log_file.display()
            )
        }
        Ok(res) if res.timed_out => {
            let shared_note = if res.detached {
                ", shared prefix still running"
            } else {
                ""
            };
            format!(
                "Timed out (exit {}{shared_note}, log={})",
                res.exit_code,
                res.log_file.display()
            )
        }
        Ok(res) if res.detached => {
            format!(
                "Detached (shared prefix still running, primary exit={}, log={})",
                res.exit_code,
                res.log_file.display()
            )
        }
        Ok(res) => {
            format!(
                "Finished (exit={}, log={})",
                res.exit_code,
                res.log_file.display()
            )
        }
        Err(err) => format!("Run failed: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::CheckItem;
    use crate::engine::EngineKind;
    use crate::prefix::PrefixMetadata;
    use crate::recipe::{
        EngineConfig, GameConfig, GraphicsBackendKind, GraphicsConfig, PrefixArch, PrefixConfig,
        SCHEMA_VERSION, SyncMode,
    };
    use ratatui::backend::TestBackend;
    use std::collections::BTreeMap;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn sample_state() -> AppState {
        let mut state = AppState::empty("PHOTON_HOME=/tmp/test".to_string());
        state.recipes.push((
            PathBuf::from("/tmp/heaven.toml"),
            Recipe {
                schema_version: SCHEMA_VERSION,
                game: GameConfig {
                    id: "unigine-heaven".to_string(),
                    name: Some("Unigine Heaven".to_string()),
                    exe: "Heaven.exe".to_string(),
                    args: Vec::new(),
                    workdir: None,
                },
                engine: EngineConfig {
                    wine: "sikarugir-10.0_8".to_string(),
                    sync: SyncMode::Auto,
                },
                graphics: GraphicsConfig {
                    backend: GraphicsBackendKind::Dxmt,
                    version: Some("v0.81".to_string()),
                    hud: true,
                },
                prefix: PrefixConfig::default(),
                env: BTreeMap::new(),
                process_overrides: Default::default(),
            },
        ));
        state.wines.push(WineEngine {
            id: "sikarugir-10.0_8".to_string(),
            kind: EngineKind::Wine,
            version: "10.0_8".to_string(),
            root: ".".to_string(),
            wine_bin: "bin/wine".to_string(),
            wineserver_bin: "bin/wineserver".to_string(),
            supports_msync: true,
            supports_esync: true,
            supports_dxmt_metal_view: true,
            supports_wow64: true,
            sha256: None,
        });
        state.snapshots.push(SnapshotMetadata {
            id: "clean-baseline".to_string(),
            game_id: "unigine-heaven".to_string(),
            created_at_unix: 1_700_000_000,
            note: Some("pre-mod".to_string()),
            prefix: PrefixMetadata {
                game_id: "unigine-heaven".to_string(),
                wine_id: "sikarugir-10.0_8".to_string(),
                backend: "dxmt".to_string(),
                backend_version: Some("v0.81".to_string()),
                arch: PrefixArch::Wow64,
                headless_safe: true,
                managed_app_defaults: BTreeMap::new(),
                managed_global_dll_overrides: Vec::new(),
                installed_deps: Vec::new(),
            },
        });
        state.doctor = DoctorReport {
            checks: vec![CheckItem {
                name: "rosetta2",
                status: CheckStatus::Pass,
                detail: "available".to_string(),
            }],
        };
        state
    }

    #[test]
    fn navigation_hud_cycle_and_empty_list_safety() {
        let mut empty = AppState::empty("XDG".to_string());
        assert_eq!(empty.handle_key(key(KeyCode::Down)), TuiAction::None);
        assert_eq!(empty.handle_key(key(KeyCode::Up)), TuiAction::None);
        assert_eq!(empty.handle_key(key(KeyCode::Enter)), TuiAction::None);
        assert_eq!(empty.recipe_idx, 0);

        empty.handle_key(key(KeyCode::Tab));
        assert_eq!(empty.tab, Tab::Engines);
        empty.handle_key(key(KeyCode::BackTab));
        assert_eq!(empty.tab, Tab::Recipes);

        empty.handle_key(key(KeyCode::Char('h')));
        assert_eq!(empty.hud_override, HudOverride::On);
        empty.handle_key(key(KeyCode::Char('h')));
        assert_eq!(empty.hud_override, HudOverride::Off);
        empty.handle_key(key(KeyCode::Char('h')));
        assert_eq!(empty.hud_override, HudOverride::Auto);

        assert_eq!(empty.handle_key(key(KeyCode::Char('R'))), TuiAction::Refresh);
        assert_eq!(empty.handle_key(key(KeyCode::Char('q'))), TuiAction::Quit);
        assert!(empty.should_quit);
    }

    #[test]
    fn snapshot_restore_and_delete_require_two_step_confirmation() {
        let mut state = sample_state();
        state.tab = Tab::Snapshots;

        // Pressing Enter asks for confirmation; pressing 'n' cancels.
        assert_eq!(state.handle_key(key(KeyCode::Enter)), TuiAction::None);
        assert!(state.pending_confirm.is_some());
        assert!(!state.should_quit);
        assert_eq!(state.handle_key(key(KeyCode::Char('n'))), TuiAction::None);
        assert!(state.pending_confirm.is_none());

        // Pressing Enter then 'q' cancels confirmation instead of quitting.
        state.handle_key(key(KeyCode::Enter));
        assert_eq!(state.handle_key(key(KeyCode::Char('q'))), TuiAction::None);
        assert!(!state.should_quit);

        // Pressing 'x' then 'y' emits DeleteSnapshot.
        assert_eq!(state.handle_key(key(KeyCode::Char('x'))), TuiAction::None);
        assert_eq!(
            state.handle_key(key(KeyCode::Char('y'))),
            TuiAction::DeleteSnapshot {
                game_id: "unigine-heaven".to_string(),
                snapshot_id: "clean-baseline".to_string(),
            }
        );

        // Pressing 'r' (lowercase) prompts restore; pressing 'R' (Shift+R) refreshes globally.
        assert_eq!(state.handle_key(key(KeyCode::Char('R'))), TuiAction::Refresh);
        assert!(state.pending_confirm.is_none());
        assert_eq!(state.handle_key(key(KeyCode::Char('r'))), TuiAction::None);
        assert!(state.pending_confirm.is_some());
        assert_eq!(
            state.handle_key(key(KeyCode::Char('y'))),
            TuiAction::RestoreSnapshot {
                game_id: "unigine-heaven".to_string(),
                snapshot_id: "clean-baseline".to_string(),
            }
        );

        // Help overlay toggles cleanly with '?'
        assert!(!state.show_help);
        state.handle_key(key(KeyCode::Char('?')));
        assert!(state.show_help);
        state.handle_key(key(KeyCode::Char('?')));
        assert!(!state.show_help);

        // Pressing Enter then 'y' emits RestoreSnapshot.
        assert_eq!(state.handle_key(key(KeyCode::Enter)), TuiAction::None);
        assert_eq!(
            state.handle_key(key(KeyCode::Char('y'))),
            TuiAction::RestoreSnapshot {
                game_id: "unigine-heaven".to_string(),
                snapshot_id: "clean-baseline".to_string(),
            }
        );

        // Ctrl-C on Snapshots tab cancels pending confirm instead of creating snapshot;
        // second Ctrl-C quits cleanly.
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(state.handle_key(key(KeyCode::Enter)), TuiAction::None);
        assert!(state.pending_confirm.is_some());
        assert_eq!(state.handle_key(ctrl_c), TuiAction::None);
        assert!(state.pending_confirm.is_none());
        assert!(!state.should_quit);
        assert_eq!(state.handle_key(ctrl_c), TuiAction::Quit);
        assert!(state.should_quit);
    }

    #[test]
    fn switching_recipes_or_entering_snapshots_triggers_refresh_snapshots() {
        let mut state = sample_state();
        let second = state.recipes[0].clone();
        state.recipes.push(second);

        assert_eq!(
            state.handle_key(key(KeyCode::Down)),
            TuiAction::RefreshSnapshots
        );
        assert_eq!(state.recipe_idx, 1);

        assert_eq!(
            state.handle_key(key(KeyCode::Char('3'))),
            TuiAction::RefreshSnapshots
        );
        assert_eq!(state.tab, Tab::Snapshots);

        state.tab = Tab::Engines;
        assert_eq!(
            state.handle_key(key(KeyCode::Tab)),
            TuiAction::RefreshSnapshots
        );
        assert_eq!(state.tab, Tab::Snapshots);
    }

    #[test]
    fn draw_ui_renders_all_tabs_and_confirmation_banner() {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        let mut state = sample_state();

        terminal.draw(|f| draw_ui(f, &state)).unwrap();
        let recipes_txt = buffer_text(&terminal);
        assert!(recipes_txt.contains("Photon"));
        assert!(recipes_txt.contains("unigine-heaven"));
        assert!(recipes_txt.contains("sikarugir-10.0_8"));
        assert!(recipes_txt.contains("[i] Init(no-deps)"));
        assert!(recipes_txt.contains("[d] Snaps"));
        assert!(recipes_txt.contains("backend=dxmt(v0.81)"));
        assert!(recipes_txt.contains("arch=win64"));

        state.tab = Tab::Engines;
        terminal.draw(|f| draw_ui(f, &state)).unwrap();
        let engines_txt = buffer_text(&terminal);
        assert!(engines_txt.contains("msync=true"));
        assert!(engines_txt.contains("metal_view=true"));
        assert!(!engines_txt.contains("HUD:"));
        assert!(!engines_txt.contains("[Enter/r] Run"));

        state.tab = Tab::Snapshots;
        state.handle_key(key(KeyCode::Enter));
        terminal.draw(|f| draw_ui(f, &state)).unwrap();
        let snaps_txt = buffer_text(&terminal);
        assert!(snaps_txt.contains("clean-baseline"));
        assert!(snaps_txt.contains("Press 'y' to confirm"));
        assert!(snaps_txt.contains("arch=wow64"));

        state.pending_confirm = None;
        state.tab = Tab::Doctor;
        terminal.draw(|f| draw_ui(f, &state)).unwrap();
        let doctor_txt = buffer_text(&terminal);
        assert!(doctor_txt.contains("[PASS] rosetta2: available"));
        assert!(!doctor_txt.contains("HUD:"));
        assert!(!doctor_txt.contains("[Enter/r] Run"));
    }

    #[test]
    fn app_state_load_reads_real_temp_photon_home() {
        let tmp = tempfile::TempDir::new().unwrap();
        let paths =
            PhotonPaths::resolve_from_env(Some(tmp.path()), None, None, None, None).unwrap();
        paths.ensure_dirs().unwrap();
        let state = AppState::load(&paths);
        assert!(state.path_label.contains("PHOTON_HOME="));
        assert!(state.recipes.is_empty());
        assert!(!state.doctor.checks.is_empty());
    }

    #[test]
    fn format_run_status_handles_all_outcomes() {
        let log = PathBuf::from("/tmp/run.log");

        assert_eq!(
            format_run_status(&Ok(RunResult {
                exit_code: 130,
                timed_out: false,
                interrupted: true,
                detached: false,
                user_detached: false,
                log_file: log.clone(),
                dry_run: false,
            })),
            "Interrupted (exit 130, log=/tmp/run.log)"
        );
        assert_eq!(
            format_run_status(&Ok(RunResult {
                exit_code: 130,
                timed_out: false,
                interrupted: true,
                detached: true,
                user_detached: false,
                log_file: log.clone(),
                dry_run: false,
            })),
            "Interrupted (exit 130, shared prefix still running, log=/tmp/run.log)"
        );
        assert_eq!(
            format_run_status(&Ok(RunResult {
                exit_code: 124,
                timed_out: true,
                interrupted: false,
                detached: false,
                user_detached: false,
                log_file: log.clone(),
                dry_run: false,
            })),
            "Timed out (exit 124, log=/tmp/run.log)"
        );
        assert_eq!(
            format_run_status(&Ok(RunResult {
                exit_code: 124,
                timed_out: true,
                interrupted: false,
                detached: true,
                user_detached: false,
                log_file: log.clone(),
                dry_run: false,
            })),
            "Timed out (exit 124, shared prefix still running, log=/tmp/run.log)"
        );
        assert_eq!(
            format_run_status(&Ok(RunResult {
                exit_code: 42,
                timed_out: false,
                interrupted: false,
                detached: true,
                user_detached: false,
                log_file: log.clone(),
                dry_run: false,
            })),
            "Detached (shared prefix still running, primary exit=42, log=/tmp/run.log)"
        );
        assert_eq!(
            format_run_status(&Ok(RunResult {
                exit_code: 0,
                timed_out: false,
                interrupted: false,
                detached: false,
                user_detached: false,
                log_file: log,
                dry_run: false,
            })),
            "Finished (exit=0, log=/tmp/run.log)"
        );
        assert_eq!(
            format_run_status(&Err(PhotonError::InvalidInput("boom".to_string()))),
            "Run failed: invalid input: boom"
        );
    }
}
