//! Sidebar status line: git branch and listening ports of each workspace.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;

use super::{State, Workspace};
use crate::pane;
use crate::workspace_probe::{self, ProbeRequest, WorkspaceStatus};

const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
/// Ports beyond this many are only listed in the tooltip.
const MAX_VISIBLE_PORTS: usize = 3;

/// The status line widgets of one sidebar row.
pub(super) struct StatusLine {
    container: gtk::Box,
    branch: gtk::Label,
    ports: gtk::Label,
}

impl StatusLine {
    /// Append a hidden status line to a row made by `build_sidebar_row`.
    pub(super) fn append_to(row: &gtk::ListBoxRow) -> Self {
        let branch = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .visible(false)
            .build();
        branch.add_css_class("limux-ws-branch");
        let ports = gtk::Label::builder().xalign(0.0).visible(false).build();
        ports.add_css_class("limux-ws-ports");

        let container = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .margin_start(8)
            .visible(false)
            .build();
        container.append(&branch);
        container.append(&ports);
        if let Some(content) = row.child().and_downcast::<gtk::Box>() {
            content.append(&container);
        }
        Self {
            container,
            branch,
            ports,
        }
    }

    fn show(&self, status: &WorkspaceStatus) {
        let branch = status.branch.as_deref();
        set_label(&self.branch, branch.unwrap_or_default(), branch);
        set_label(
            &self.ports,
            &ports_text(&status.ports),
            Some(&ports_tooltip(&status.ports)),
        );
        self.container
            .set_visible(branch.is_some() || !status.ports.is_empty());
    }
}

fn set_label(label: &gtk::Label, text: &str, tooltip: Option<&str>) {
    label.set_visible(!text.is_empty());
    if label.label() != text {
        label.set_label(text);
    }
    let tooltip = tooltip.filter(|tooltip| !tooltip.is_empty());
    if label.tooltip_text().as_deref() != tooltip {
        label.set_tooltip_text(tooltip);
    }
}

fn ports_text(ports: &BTreeSet<u16>) -> String {
    let mut parts: Vec<String> = ports
        .iter()
        .take(MAX_VISIBLE_PORTS)
        .map(|port| format!(":{port}"))
        .collect();
    if ports.len() > MAX_VISIBLE_PORTS {
        parts.push(format!("+{}", ports.len() - MAX_VISIBLE_PORTS));
    }
    parts.join(" ")
}

fn ports_tooltip(ports: &BTreeSet<u16>) -> String {
    if ports.is_empty() {
        return String::new();
    }
    let ports: Vec<String> = ports.iter().map(u16::to_string).collect();
    format!("Listening on {}", ports.join(", "))
}

/// Refresh the status lines until the window goes away.
pub(super) fn start(state: &State) {
    let state = Rc::downgrade(state);
    glib::MainContext::default().spawn_local(async move {
        loop {
            let Some(requests) = state.upgrade().map(|state| probe_requests(&state)) else {
                return;
            };
            // Awaiting the worker keeps a slow filesystem from piling up probes.
            if !requests.is_empty() {
                let result =
                    gtk::gio::spawn_blocking(move || workspace_probe::probe(requests)).await;
                let Some(state) = state.upgrade() else {
                    return;
                };
                if let Ok(statuses) = result {
                    apply(&state, &statuses);
                }
            }
            glib::timeout_future(REFRESH_INTERVAL).await;
        }
    });
}

fn enabled(state: &State) -> bool {
    let app_state = state.borrow();
    let enabled = app_state.config.borrow().appearance.show_workspace_status;
    enabled
}

/// Empty while the status lines are off or nobody can see the sidebar.
fn probe_requests(state: &State) -> Vec<ProbeRequest> {
    if !enabled(state) {
        return Vec::new();
    }
    let app_state = state.borrow();
    if !app_state.sidebar_list.is_mapped() {
        return Vec::new();
    }
    app_state.workspaces.iter().map(probe_request).collect()
}

fn probe_request(workspace: &Workspace) -> ProbeRequest {
    let panes = workspace.split_container.panes();
    // The directory of an SSH terminal is a path on the other machine.
    let is_remote = panes
        .iter()
        .any(|pane| pane::active_terminal_ssh_for_widget(pane).is_some());
    let directory = (!is_remote)
        .then(|| {
            workspace
                .cwd
                .borrow()
                .clone()
                .or_else(|| workspace.folder_path.clone())
        })
        .flatten()
        .map(PathBuf::from);
    ProbeRequest {
        workspace_id: workspace.id.clone(),
        directory,
        tab_ids: panes.iter().flat_map(pane::tab_ids_in_pane).collect(),
    }
}

fn apply(state: &State, statuses: &HashMap<String, WorkspaceStatus>) {
    // The setting may have been turned off while the probe ran.
    if !enabled(state) {
        return;
    }
    for workspace in &state.borrow().workspaces {
        if let Some(status) = statuses.get(&workspace.id) {
            workspace.status_line.show(status);
        }
    }
}

/// Hide the lines at once when they are turned off; the next refresh fills
/// them again when they are turned on.
pub(super) fn sync_visibility(state: &State, show_workspace_status: bool) {
    if show_workspace_status {
        return;
    }
    for workspace in &state.borrow().workspaces {
        workspace.status_line.show(&WorkspaceStatus::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_ports_are_counted_and_listed_in_the_tooltip() {
        let ports = BTreeSet::from([3000, 5173, 8080, 9229, 9230]);
        assert_eq!(ports_text(&ports), ":3000 :5173 :8080 +2");
        assert_eq!(
            ports_tooltip(&ports),
            "Listening on 3000, 5173, 8080, 9229, 9230"
        );
        assert_eq!(ports_text(&BTreeSet::from([3000])), ":3000");
        assert_eq!(ports_text(&BTreeSet::new()), "");
        assert_eq!(ports_tooltip(&BTreeSet::new()), "");
    }

    #[test]
    #[ignore = "requires GTK; exercised by xvfb-smoke-test.sh"]
    fn status_line_takes_no_room_until_it_has_something_to_show() {
        gtk::init().expect("initialize GTK");
        let (row, ..) = super::super::build_sidebar_row("Workspace", None, true);
        let height = || row.measure(gtk::Orientation::Vertical, -1).0;
        let bare = height();
        let line = StatusLine::append_to(&row);
        assert_eq!(height(), bare);

        line.show(&WorkspaceStatus {
            branch: Some("main".to_string()),
            ports: BTreeSet::from([3000]),
        });
        assert!(height() > bare);
        assert_eq!(line.branch.label(), "main");
        assert_eq!(line.ports.label(), ":3000");

        line.show(&WorkspaceStatus::default());
        assert_eq!(height(), bare);
    }
}
