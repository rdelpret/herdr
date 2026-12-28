//! Plugin slots (fork): always-on terminals outside every tab, each running a program the
//! config names, which shell clients draw in a fixed place: the bottom of the sidebar
//! (`ui.sidebar_terminal`) and the dock under every tab's panes (`ui.dock_terminal`). Like the
//! popup a slot belongs to no workspace and is never saved with the session; unlike it, it is
//! always on, started again a few seconds after its program exits, and restarted on request
//! (a right-click in the client). A slot is spawned lazily, once its size is known: the
//! sidebar's from a client's report, the dock's from the server's own geometry.

use std::time::{Duration, Instant};

use crate::app::App;
use crate::layout::PaneId;
use crate::pane::PaneLaunchEnv;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState};

/// How long an exited slot program waits before it is started again.
const RESPAWN_DELAY: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum PluginSlot {
    Sidebar,
    Dock,
}

impl PluginSlot {
    pub(crate) const ALL: [PluginSlot; 2] = [PluginSlot::Sidebar, PluginSlot::Dock];

    pub(crate) fn name(self) -> &'static str {
        match self {
            PluginSlot::Sidebar => "sidebar",
            PluginSlot::Dock => "dock",
        }
    }

    pub(crate) fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|slot| slot.name() == name)
    }
}

/// A slot's running terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SlotTerminal {
    pub pane_id: PaneId,
    pub terminal_id: TerminalId,
    pub cols: u16,
    pub rows: u16,
}

/// One slot: its running terminal, what it should run, its size, and when it last exited.
#[derive(Clone, Debug, Default)]
pub(crate) struct SlotEntry {
    pub running: Option<SlotTerminal>,
    /// The program and its arguments; empty turns the slot off.
    pub argv: Vec<String>,
    /// The size to run at, in cells (cols, rows), once known.
    pub size: Option<(u16, u16)>,
    /// When the program last exited, so it is not restarted in a tight loop.
    pub exited_at: Option<Instant>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PluginSlots {
    pub sidebar: SlotEntry,
    pub dock: SlotEntry,
}

impl PluginSlots {
    pub(crate) fn new(sidebar: Vec<String>, dock: Vec<String>) -> Self {
        Self {
            sidebar: SlotEntry {
                argv: sidebar,
                ..SlotEntry::default()
            },
            dock: SlotEntry {
                argv: dock,
                ..SlotEntry::default()
            },
        }
    }

    pub(crate) fn get(&self, slot: PluginSlot) -> &SlotEntry {
        match slot {
            PluginSlot::Sidebar => &self.sidebar,
            PluginSlot::Dock => &self.dock,
        }
    }

    pub(crate) fn get_mut(&mut self, slot: PluginSlot) -> &mut SlotEntry {
        match slot {
            PluginSlot::Sidebar => &mut self.sidebar,
            PluginSlot::Dock => &mut self.dock,
        }
    }

    /// The running slot terminals, with their slot.
    pub(crate) fn running(&self) -> impl Iterator<Item = (PluginSlot, &SlotTerminal)> {
        PluginSlot::ALL.into_iter().filter_map(|slot| {
            self.get(slot)
                .running
                .as_ref()
                .map(|running| (slot, running))
        })
    }

    pub(crate) fn slot_for_pane(&self, pane_id: PaneId) -> Option<PluginSlot> {
        self.running()
            .find(|(_, running)| running.pane_id == pane_id)
            .map(|(slot, _)| slot)
    }

    pub(crate) fn slot_for_terminal(
        &self,
        terminal_id: &str,
    ) -> Option<(PluginSlot, SlotTerminal)> {
        self.running()
            .find(|(_, running)| running.terminal_id.as_str() == terminal_id)
            .map(|(slot, running)| (slot, running.clone()))
    }
}

impl App {
    /// Takes a client's report of a slot's size (the sidebar's; the dock's is the server's).
    pub(crate) fn report_plugin_slot_size(&mut self, slot: PluginSlot, cols: u16, rows: u16) {
        if cols == 0 || rows == 0 {
            return;
        }
        self.state.plugin_slots.get_mut(slot).size = Some((cols, rows));
        self.ensure_plugin_slot(slot);
    }

    /// Restarts a slot's program now, which also picks up a rebuilt binary.
    pub(crate) fn reload_plugin_slot(&mut self, slot: PluginSlot) {
        self.close_plugin_slot(slot);
        self.state.plugin_slots.get_mut(slot).exited_at = None;
        self.ensure_plugin_slot(slot);
    }

    /// Brings every slot in line with its config (on the server's timer).
    pub(crate) fn ensure_plugin_slots(&mut self) {
        // The dock's size follows the server's own geometry.
        let dock_size = self.state.dock.terminal_size();
        if dock_size.is_some() {
            self.state.plugin_slots.dock.size = dock_size;
        }
        for slot in PluginSlot::ALL {
            self.ensure_plugin_slot(slot);
        }
    }

    /// Starts a slot's program when configured, sized and not cooling down after an exit;
    /// resizes it to its size; stops it when the config no longer names a program.
    fn ensure_plugin_slot(&mut self, slot: PluginSlot) {
        let entry = self.state.plugin_slots.get(slot).clone();
        if entry.argv.is_empty() {
            self.close_plugin_slot(slot);
            return;
        }
        let Some((cols, rows)) = entry.size else {
            return;
        };
        if let Some(running) = self.state.plugin_slots.get_mut(slot).running.as_mut() {
            if (running.cols, running.rows) != (cols, rows) {
                running.cols = cols;
                running.rows = rows;
                if let Some(runtime) = self.terminal_runtimes.get(&running.terminal_id) {
                    runtime.resize(rows, cols, 0, 0);
                }
                self.render_dirty.request_generic();
            }
            return;
        }
        if entry
            .exited_at
            .is_some_and(|at| at.elapsed() < RESPAWN_DELAY)
        {
            return;
        }
        if let Err(err) = self.spawn_plugin_slot(slot, &entry.argv, cols, rows) {
            tracing::warn!(slot = slot.name(), error = %err, "plugin slot failed to start");
            self.state.plugin_slots.get_mut(slot).exited_at = Some(Instant::now());
        }
    }

    fn spawn_plugin_slot(
        &mut self,
        slot: PluginSlot,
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
        self.state.plugin_slots.get_mut(slot).running = Some(SlotTerminal {
            pane_id,
            terminal_id,
            cols,
            rows,
        });
        self.render_dirty.request_generic();
        Ok(())
    }

    pub(crate) fn close_plugin_slot(&mut self, slot: PluginSlot) -> bool {
        let Some(running) = self.state.plugin_slots.get_mut(slot).running.take() else {
            return false;
        };
        self.state
            .direct_attach_resize_locks
            .remove(&running.terminal_id);
        self.state.terminals.remove(&running.terminal_id);
        self.shutdown_terminal_runtime(running.terminal_id);
        self.render_dirty.request_generic();
        self.render_notify.notify_one();
        true
    }

    /// A slot's program exited: drop its terminal, and start it again after a pause.
    pub(crate) fn plugin_slot_exited(&mut self, slot: PluginSlot) {
        self.close_plugin_slot(slot);
        self.state.plugin_slots.get_mut(slot).exited_at = Some(Instant::now());
    }

    /// Takes a new config's programs: a slot whose program changed stops and starts again.
    pub(crate) fn configure_plugin_slots(&mut self, sidebar: &[String], dock: &[String]) {
        for (slot, argv) in [(PluginSlot::Sidebar, sidebar), (PluginSlot::Dock, dock)] {
            if self.state.plugin_slots.get(slot).argv != argv {
                self.state.plugin_slots.get_mut(slot).argv = argv.to_vec();
                self.reload_plugin_slot(slot);
            }
        }
    }
}
