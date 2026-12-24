//! Sidebar status line: git branch, pull request and listening ports of each
//! workspace.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;

use super::{State, Workspace};
use crate::app_config::AppConfig;
use crate::pane;
use crate::pull_request::{self, Lookup, PullRequest, PullRequestState};
use crate::workspace_probe::{self, Checkout, TabProcesses};

const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
/// Ports beyond this many are only listed in the tooltip.
const MAX_VISIBLE_PORTS: usize = 2;
/// Room kept for the branch when the row is narrow; fits a short commit.
const MIN_BRANCH_CHARS: i32 = 8;

/// The status line widgets of one sidebar row.
pub(super) struct StatusLine {
    container: gtk::Box,
    branch: gtk::Label,
    pull_request: gtk::Label,
    /// Where a click on the pull request goes.
    pull_request_url: Rc<RefCell<String>>,
    ports: gtk::Label,
    /// Set while a branch lookup runs. A lookup stuck on a hung network mount
    /// then holds up only its own workspace, with a single worker thread.
    branch_lookup_running: Rc<Cell<bool>>,
}

impl StatusLine {
    /// Append a hidden status line to a row made by `build_sidebar_row`.
    pub(super) fn append_to(row: &gtk::ListBoxRow) -> Self {
        let branch = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .width_chars(MIN_BRANCH_CHARS)
            .visible(false)
            .build();
        branch.add_css_class("limux-ws-branch");
        let pull_request = gtk::Label::builder().visible(false).build();
        pull_request.add_css_class("limux-ws-pull-request");
        pull_request.set_cursor_from_name(Some("pointer"));
        let pull_request_url = Rc::new(RefCell::new(String::new()));
        let click = gtk::GestureClick::new();
        click.connect_released({
            let url = pull_request_url.clone();
            move |gesture, _, _, _| {
                // Keep the click from selecting the workspace as well.
                gesture.set_state(gtk::EventSequenceState::Claimed);
                pane::open_url_in_external_browser(&url.borrow());
            }
        });
        pull_request.add_controller(click);
        let ports = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .visible(false)
            .build();
        ports.add_css_class("limux-ws-ports");

        let container = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .margin_start(8)
            .visible(false)
            .build();
        container.append(&branch);
        container.append(&pull_request);
        container.append(&ports);
        if let Some(content) = row.child().and_downcast::<gtk::Box>() {
            content.append(&container);
        }
        Self {
            container,
            branch,
            pull_request,
            pull_request_url,
            ports,
            branch_lookup_running: Rc::new(Cell::new(false)),
        }
    }

    fn show_branch(&self, branch: Option<&str>) {
        set_label(&self.branch, branch.unwrap_or_default(), branch);
        self.sync_visible();
    }

    fn show_pull_request(&self, pull_request: Option<&PullRequest>) {
        let Some(pull_request) = pull_request else {
            set_label(&self.pull_request, "", None);
            return;
        };
        let state = pull_request.state.as_str();
        set_label(
            &self.pull_request,
            &format!("#{}", pull_request.number),
            Some(&format!("{} ({state})", pull_request.title)),
        );
        for other in PullRequestState::ALL {
            if other == pull_request.state {
                self.pull_request.add_css_class(other.as_str());
            } else {
                self.pull_request.remove_css_class(other.as_str());
            }
        }
        self.pull_request_url.replace(pull_request.url.clone());
    }

    #[cfg(test)]
    pub(super) fn branch_text(&self) -> String {
        self.branch.label().to_string()
    }

    fn show_ports(&self, ports: &BTreeSet<u16>) {
        set_label(&self.ports, &ports_text(ports), Some(&ports_tooltip(ports)));
        self.sync_visible();
    }

    fn sync_visible(&self) {
        self.container
            .set_visible(self.branch.get_visible() || self.ports.get_visible());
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
            let Some(wanted) = state.upgrade().map(|state| is_wanted(&state)) else {
                return;
            };
            if wanted {
                let tabs = gtk::gio::spawn_blocking(workspace_probe::tab_processes).await;
                let Some(state) = state.upgrade() else {
                    return;
                };
                // The setting may have been turned off in the meantime.
                if let (Ok(tabs), true) = (tabs, is_wanted(&state)) {
                    refresh(&state, &tabs);
                }
            }
            glib::timeout_future(REFRESH_INTERVAL).await;
        }
    });
}

/// False while the status lines are off or nobody can see the sidebar.
fn is_wanted(state: &State) -> bool {
    let app_state = state.borrow();
    let enabled = app_state.config.borrow().appearance.show_workspace_status;
    enabled && app_state.sidebar_list.is_mapped()
}

fn refresh(state: &State, tabs: &HashMap<String, TabProcesses>) {
    let app_state = state.borrow();
    for workspace in &app_state.workspaces {
        let ports = workspace
            .split_container
            .panes()
            .iter()
            .flat_map(pane::tab_ids_in_pane)
            .filter_map(|tab_id| tabs.get(&tab_id))
            .flat_map(|tab| tab.ports.iter().copied())
            .collect();
        workspace.status_line.show_ports(&ports);

        let current_pane = app_state
            .current_pane_by_workspace
            .get(&workspace.id)
            .copied();
        match workspace_directory(workspace, current_pane, tabs) {
            Some(directory) => look_up_branch(state, workspace, directory),
            None => {
                workspace.status_line.show_branch(None);
                workspace.status_line.show_pull_request(None);
            }
        }
    }
}

/// The local directory the workspace is being used in: that of the active tab
/// in the pane that has, or last had, the focus.
fn workspace_directory(
    workspace: &Workspace,
    current_pane: Option<u32>,
    tabs: &HashMap<String, TabProcesses>,
) -> Option<PathBuf> {
    let pane_widget = current_pane
        .and_then(|pane_id| pane::pane_widget_for_workspace(&workspace.id, pane_id))
        .unwrap_or_else(|| workspace.split_container.shown_pane());
    // The directory of an SSH terminal is on the other machine.
    if pane::active_terminal_ssh_for_widget(&pane_widget).is_some() {
        return None;
    }
    let tab_id = pane::active_tab_in_pane(&pane_widget);
    tab_id
        .as_ref()
        .and_then(|tab_id| tabs.get(tab_id)?.directory.clone())
        .or_else(|| {
            pane::tab_working_directory(&pane_widget, tab_id.as_deref()?).map(PathBuf::from)
        })
        // Browser tabs, and terminals that have not started yet.
        .or_else(|| workspace.cwd.borrow().clone().map(PathBuf::from))
        .or_else(|| workspace.folder_path.clone().map(PathBuf::from))
}

fn look_up_branch(state: &State, workspace: &Workspace, directory: PathBuf) {
    let running = workspace.status_line.branch_lookup_running.clone();
    if running.replace(true) {
        return;
    }
    let state = Rc::downgrade(state);
    let workspace_id = workspace.id.clone();
    glib::MainContext::default().spawn_local(async move {
        let checkout =
            gtk::gio::spawn_blocking(move || workspace_probe::git_checkout(&directory)).await;
        running.set(false);
        let (Some(state), Ok(checkout)) = (state.upgrade(), checkout) else {
            return;
        };
        if !is_wanted(&state) {
            return;
        }
        let app_state = state.borrow();
        if let Some(workspace) = app_state
            .workspaces
            .iter()
            .find(|workspace| workspace.id == workspace_id)
        {
            let branch = checkout.as_ref().map(|checkout| checkout.branch.as_str());
            workspace.status_line.show_branch(branch);
            let show = app_state.config.borrow().appearance.show_pull_requests;
            let pull_request = checkout
                .filter(|_| show)
                .and_then(|checkout| pull_request_of(&app_state.pull_requests, checkout));
            workspace
                .status_line
                .show_pull_request(pull_request.as_ref());
        }
    });
}

/// What is known about the pull request of a branch. A lookup that this starts
/// shows its result at a later refresh.
fn pull_request_of(
    pull_requests: &Rc<RefCell<pull_request::PullRequests>>,
    checkout: Checkout,
) -> Option<PullRequest> {
    let (known, look_up) = pull_requests.borrow_mut().get(&checkout, Instant::now());
    if look_up {
        let pull_requests = pull_requests.clone();
        glib::MainContext::default().spawn_local(async move {
            let asked = checkout.clone();
            let result = gtk::gio::spawn_blocking(move || pull_request::look_up(&asked)).await;
            pull_requests
                .borrow_mut()
                .finish(&checkout, result.unwrap_or(Lookup::Failed));
        });
    }
    known
}

/// Hide the lines at once when they are turned off; the next refresh fills
/// them again when they are turned on.
pub(super) fn sync_visibility(state: &State, config: &AppConfig) {
    let (show_status, show_pull_requests) = (
        config.appearance.show_workspace_status,
        config.appearance.show_pull_requests,
    );
    for workspace in &state.borrow().workspaces {
        if !show_status || !show_pull_requests {
            workspace.status_line.show_pull_request(None);
        }
        if show_status {
            continue;
        }
        workspace.status_line.show_branch(None);
        workspace.status_line.show_ports(&BTreeSet::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_ports_are_counted_and_listed_in_the_tooltip() {
        let ports = BTreeSet::from([3000, 5173, 8080, 9229, 9230]);
        assert_eq!(ports_text(&ports), ":3000 :5173 +3");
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

        line.show_branch(Some("main"));
        line.show_ports(&BTreeSet::from([3000]));
        assert!(height() > bare);
        assert_eq!(line.branch.label(), "main");
        assert_eq!(line.ports.label(), ":3000");

        let mut pull_request = PullRequest {
            number: 12,
            title: "Add it".to_string(),
            url: "https://github.com/a/b/pull/12".to_string(),
            state: PullRequestState::Open,
        };
        line.show_pull_request(Some(&pull_request));
        assert_eq!(line.pull_request.label(), "#12");
        pull_request.state = PullRequestState::Merged;
        line.show_pull_request(Some(&pull_request));
        assert!(line.pull_request.has_css_class("merged"));
        assert!(!line.pull_request.has_css_class("open"));
        line.show_pull_request(None);
        assert!(!line.pull_request.get_visible());

        line.show_branch(None);
        line.show_ports(&BTreeSet::new());
        assert_eq!(height(), bare);
    }
}
