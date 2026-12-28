//! The sidebar terminal (fork): one server-owned terminal outside every tab, running the argv
//! `ui.sidebar_terminal` names, which shell clients draw at the bottom of their sidebar. Like
//! the popup it belongs to no workspace and is never saved with the session; unlike it, it is
//! always on, sized by the client that shows it, and started again a few seconds after its
//! program exits. It is spawned lazily, on the first size a client reports.

use std::time::{Duration, Instant};

use crate::app::App;
use crate::layout::PaneId;
use crate::pane::PaneLaunchEnv;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};

/// How long an exited sidebar program waits before it is started again.
const RESPAWN_DELAY: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SidebarTerminalState {
    pub pane_id: PaneId,
    pub terminal_id: TerminalId,
    pub cols: u16,
    pub rows: u16,
}

/// What the server knows about the sidebar terminal besides the running one.
#[derive(Clone, Debug, Default)]
pub(crate) struct SidebarTerminalConfig {
    /// The program and its arguments; empty turns the sidebar terminal off.
    pub argv: Vec<String>,
    /// The size last reported by a client, in cells (cols, rows).
    pub size: Option<(u16, u16)>,
    /// When the program last exited, so it is not restarted in a tight loop.
    pub exited_at: Option<Instant>,
}

impl App {
    /// Takes a client's report of the sidebar terminal's size: starts the program if it is not
    /// running (and has not just exited), or resizes it.
    pub(crate) fn report_sidebar_terminal_size(&mut self, cols: u16, rows: u16) {
        if cols == 0 || rows == 0 {
            return;
        }
        self.state.sidebar_terminal_config.size = Some((cols, rows));
        self.ensure_sidebar_terminal();
    }

    /// Brings the sidebar terminal in line with its config: started when configured, sized
    /// and not cooling down after an exit; resized to the last reported size; stopped when the
    /// config no longer names a program.
    pub(crate) fn ensure_sidebar_terminal(&mut self) {
        let config = self.state.sidebar_terminal_config.clone();
        if config.argv.is_empty() {
            self.close_sidebar_terminal();
            return;
        }
        let Some((cols, rows)) = config.size else {
            return;
        };
        if let Some(sidebar) = self.state.sidebar_terminal.as_mut() {
            if (sidebar.cols, sidebar.rows) != (cols, rows) {
                sidebar.cols = cols;
                sidebar.rows = rows;
                if let Some(runtime) = self.terminal_runtimes.get(&sidebar.terminal_id) {
                    runtime.resize(rows, cols, 0, 0);
                }
                self.render_dirty.request_generic();
            }
            return;
        }
        if config
            .exited_at
            .is_some_and(|at| at.elapsed() < RESPAWN_DELAY)
        {
            return;
        }
        if let Err(err) = self.spawn_sidebar_terminal(&config.argv, cols, rows) {
            tracing::warn!(error = %err, "sidebar terminal failed to start");
            self.state.sidebar_terminal_config.exited_at = Some(Instant::now());
        }
    }

    fn spawn_sidebar_terminal(
        &mut self,
        argv: &[String],
        cols: u16,
        rows: u16,
    ) -> std::io::Result<()> {
        let cwd = std::env::var_os("HOME")
            .map(Into::into)
            .unwrap_or_else(|| std::path::PathBuf::from("/"));
        let pane_id = PaneId::alloc();
        let terminal_id = TerminalId::alloc();
        let launch_env = PaneLaunchEnv::from_extra(Vec::new()).without_pane_identity();
        let runtime = TerminalRuntime::spawn_argv_command(
            pane_id,
            rows,
            cols,
            cwd.clone(),
            argv,
            &launch_env,
            crate::pane::AgentDetection::Disabled,
            self.state.pane_scrollback_limit_bytes,
            self.state.host_terminal_theme,
            self.state.host_terminal_appearance,
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
        )?;
        self.terminal_runtimes.insert(terminal_id.clone(), runtime);
        self.state.terminals.insert(
            terminal_id.clone(),
            TerminalState::new(terminal_id.clone(), cwd).with_launch_argv(argv.to_vec()),
        );
        self.state.sidebar_terminal = Some(SidebarTerminalState {
            pane_id,
            terminal_id,
            cols,
            rows,
        });
        self.render_dirty.request_generic();
        Ok(())
    }

    pub(crate) fn close_sidebar_terminal(&mut self) -> bool {
        let Some(sidebar) = self.state.sidebar_terminal.take() else {
            return false;
        };
        self.state
            .direct_attach_resize_locks
            .remove(&sidebar.terminal_id);
        self.state.terminals.remove(&sidebar.terminal_id);
        self.shutdown_terminal_runtime(sidebar.terminal_id);
        self.render_dirty.request_generic();
        self.render_notify.notify_one();
        true
    }

    /// The sidebar program exited: drop its terminal, and start it again after a pause.
    pub(crate) fn sidebar_terminal_exited(&mut self) {
        self.close_sidebar_terminal();
        self.state.sidebar_terminal_config.exited_at = Some(Instant::now());
    }

    pub(crate) fn is_sidebar_terminal_pane(&self, pane_id: PaneId) -> bool {
        self.state
            .sidebar_terminal
            .as_ref()
            .is_some_and(|sidebar| sidebar.pane_id == pane_id)
    }
}
