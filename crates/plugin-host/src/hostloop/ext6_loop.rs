//! The host thread's part of API 1.6: who publishes a share (for
//! `shares.read` on a worker), what the terminal knows about the
//! connection of ssh panes (kept per pane, given to the instances granted
//! `terminal.capture`, whether or not they ask for output now:
//! `capture2-guest.on-pane-via`), and command marks that
//! failed (to the plugin that opened the pane:
//! `terminal3-guest.on-ssh-marks-failed`).

use crabitty_core::plugins::PaneVia;
use crabitty_plugin_api::Capability;

use super::HostLoop;
use crate::caps::Check;
use crate::env::PluginShared;

impl HostLoop {
    /// What `shares.read` needs to know of `plugin`: its trust, its
    /// manifest and whether it is switched on (a plugin that does not run
    /// in this host but is switched on counts as on: its file is in the
    /// data folder of the host it runs in). `None`: not installed.
    pub(super) fn share_publisher(&self, plugin: &str) -> Option<crate::calls_1_6::Publisher> {
        let host_kind = self.env.mode.host_kind();
        let s = self.slots.iter().find(|s| s.id() == plugin)?;
        let runs_here = s.manifest.runs_in(host_kind);
        Some(crate::calls_1_6::Publisher {
            trust: s.entry.trust,
            manifest: s.manifest.clone(),
            enabled: !s.disabled && (s.unavailable.is_none() || !runs_here),
        })
    }

    /// The current instances that get `pane-via`: granted
    /// `terminal.capture`. Whether an instance asks for output now does
    /// not matter: commands reach a plugin without it, and each is
    /// labelled with its pane's connection.
    fn via_targets(&self) -> Vec<std::sync::Arc<PluginShared>> {
        self.slots
            .iter()
            .filter_map(|s| {
                let sh = s.shared.clone()?;
                (sh.generation == s.generation).then_some(sh)
            })
            .filter(|sh| {
                matches!(
                    sh.grants.check(&Capability::TerminalCapture),
                    Check::Granted
                )
            })
            .collect()
    }

    /// A pane's connection, from the window or the daemon: kept until the
    /// pane closes and given to every instance that captures now.
    pub(super) fn pane_via(&mut self, via: PaneVia) {
        let run = crabitty_core::instance::run_text(self.env.run);
        let v = crate::calls_1_6::rpc_via(&run, &via);
        self.remote.vias.keep(v.clone());
        for sh in self.via_targets() {
            sh.ext.ext6.push_via(v.clone());
            sh.nudge();
        }
    }

    /// `plugin`'s current instance said what it wants captured (on or
    /// off): every connection known now, so an instance that started after
    /// a pane opened learns of it.
    pub(super) fn vias_to(&mut self, plugin: &str) {
        if self.remote.vias.is_empty() {
            return;
        }
        let Some(sh) = self
            .slots
            .iter()
            .find(|s| s.id() == plugin)
            .and_then(|s| s.shared.clone().filter(|sh| sh.generation == s.generation))
        else {
            return;
        };
        if !matches!(
            sh.grants.check(&Capability::TerminalCapture),
            Check::Granted
        ) {
            return;
        }
        for v in self.remote.vias.all() {
            sh.ext.ext6.push_via(v);
        }
        sh.nudge();
    }

    /// The command marks of `pane` failed: told to `plugin`'s current
    /// instance, to nobody else. `plugin` is the source the terminal
    /// itself wrote into the pane's launch (the plugin that called
    /// `open-ssh`, or that contributed the profile the pane was opened
    /// from), so a pane the plugin does not hold an id for (one opened in
    /// a new window, or from its profile) is told too.
    pub(super) fn ssh_marks_failed(&mut self, plugin: &str, pane: u64, alias: &str) {
        let Some(sh) = self
            .slots
            .iter()
            .find(|s| s.id() == plugin)
            .and_then(|s| s.shared.clone().filter(|sh| sh.generation == s.generation))
        else {
            return;
        };
        sh.ext.ext6.push_marks_failed(pane, alias);
        sh.nudge();
    }
}
