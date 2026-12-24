//! Notification history and the panel that lists it.

use std::collections::HashSet;
use std::time::SystemTime;

use super::overlay_panel::PanelKind;
use super::*;

/// Older notifications are dropped beyond this many.
const MAX_ENTRIES: usize = 200;
const MAX_LIST_HEIGHT: i32 = 440;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    id: u64,
    workspace_id: String,
    /// Kept so a notification stays readable after its workspace closes.
    workspace_name: String,
    tab_id: Option<String>,
    message: String,
    at: SystemTime,
    unread: bool,
}

/// Notifications raised while their terminal was out of sight, newest first.
#[derive(Default)]
pub(super) struct NotificationLog {
    entries: VecDeque<Entry>,
    next_id: u64,
}

impl NotificationLog {
    fn record(
        &mut self,
        target: &DesktopNotificationTarget,
        workspace_name: &str,
        message: &str,
        at: SystemTime,
    ) {
        // A terminal that repeats itself moves up instead of filling the list.
        self.entries
            .retain(|entry| entry.tab_id != target.tab_id || entry.message != message);
        self.entries.push_front(Entry {
            id: self.next_id,
            workspace_id: target.workspace_id.clone(),
            workspace_name: workspace_name.to_string(),
            tab_id: target.tab_id.clone(),
            message: message.to_string(),
            at,
            unread: true,
        });
        self.next_id += 1;
        self.entries.truncate(MAX_ENTRIES);
    }

    /// Follow the unread marks of tabs and workspaces. An entry that was read
    /// stays read when its terminal calls again. Returns whether any changed.
    fn mark_read_except(
        &mut self,
        open_tabs: &HashSet<String>,
        unread_tabs: &HashSet<String>,
        unread_workspaces: &HashSet<String>,
    ) -> bool {
        let mut changed = false;
        for entry in self.entries.iter_mut().filter(|entry| entry.unread) {
            let still_unread = match &entry.tab_id {
                Some(tab_id) if unread_tabs.contains(tab_id) => true,
                Some(tab_id) if !open_tabs.contains(tab_id) => false,
                // Also covers a tab that could not be marked itself.
                _ => unread_workspaces.contains(&entry.workspace_id),
            };
            if !still_unread {
                entry.unread = false;
                changed = true;
            }
        }
        changed
    }

    pub(super) fn unread_count(&self) -> usize {
        self.entries.iter().filter(|entry| entry.unread).count()
    }
}

/// The sidebar button that opens the panel and counts what is unread.
pub(super) struct NotificationButton {
    button: gtk::Button,
    count: gtk::Label,
}

impl NotificationButton {
    pub(super) fn new() -> Self {
        let count = gtk::Label::builder().visible(false).build();
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        content.append(&gtk::Image::from_icon_name(
            "preferences-system-notifications-symbolic",
        ));
        content.append(&count);
        let button = gtk::Button::builder()
            .child(&content)
            .focus_on_click(false)
            .build();
        button.add_css_class("flat");
        button.add_css_class("limux-sidebar-ssh-btn");
        button.add_css_class("limux-sidebar-notifications-btn");
        let this = Self { button, count };
        this.show_count(0);
        this
    }

    pub(super) fn widget(&self) -> &gtk::Button {
        &self.button
    }

    fn show_count(&self, unread: usize) {
        self.count.set_visible(unread > 0);
        self.count.set_label(&if unread > 99 {
            "99+".to_string()
        } else {
            unread.to_string()
        });
        let label = match unread {
            0 => "Notifications".to_string(),
            unread => format!("Notifications ({unread} unread)"),
        };
        self.button.set_tooltip_text(Some(&label));
        self.button
            .update_property(&[gtk::accessible::Property::Label(&label)]);
        if unread > 0 {
            self.button.add_css_class("limux-has-unread");
        } else {
            self.button.remove_css_class("limux-has-unread");
        }
    }
}

/// The parts of an open panel that follow the log.
#[derive(Clone)]
pub(super) struct PanelContent {
    pub(super) list: glib::WeakRef<gtk::ListBox>,
    actions: glib::WeakRef<gtk::Box>,
}

pub(super) fn record(
    state: &State,
    target: &DesktopNotificationTarget,
    workspace_name: &str,
    message: &str,
) {
    state
        .borrow_mut()
        .notification_log
        .record(target, workspace_name, message, SystemTime::now());
    refresh(state);
}

/// Follow a workspace or pane that was closed.
pub(super) fn sync_closed_terminals(state: &State) {
    sync_read_state(state);
    // What is left of the log can have become unreachable.
    refresh(state);
}

fn open_tabs<'a>(panes: impl IntoIterator<Item = &'a gtk::Widget>) -> HashSet<String> {
    panes.into_iter().flat_map(pane::tab_ids_in_pane).collect()
}

/// Mark the entries read whose terminal or workspace no longer is unread.
pub(super) fn sync_read_state(state: &State) {
    if state.borrow().notification_log.unread_count() == 0 {
        return;
    }
    let (panes, unread_workspaces) = {
        let app_state = state.borrow();
        let panes: Vec<_> = app_state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.split_container.panes())
            .collect();
        let unread_workspaces: HashSet<_> = app_state
            .workspaces
            .iter()
            .filter(|workspace| workspace.unread)
            .map(|workspace| workspace.id.clone())
            .collect();
        (panes, unread_workspaces)
    };
    let unread_tabs: HashSet<_> = panes
        .iter()
        .filter_map(pane::unread_tabs_in_pane)
        .flat_map(|pane| pane.unread.into_iter().map(|(_, tab_id)| tab_id))
        .collect();
    let changed = state.borrow_mut().notification_log.mark_read_except(
        &open_tabs(&panes),
        &unread_tabs,
        &unread_workspaces,
    );
    if changed {
        refresh(state);
    }
}

fn refresh(state: &State) {
    let content = {
        let app_state = state.borrow();
        app_state
            .notification_button
            .show_count(app_state.notification_log.unread_count());
        app_state
            .panel_host
            .is_open(PanelKind::Notifications)
            .then(|| app_state.notification_content.clone())
            .flatten()
    };
    if let Some(content) = content {
        fill(state, &content);
    }
}

pub(super) fn toggle(state: &State) {
    let host = state.borrow().panel_host.clone();
    if host.is_open(PanelKind::Notifications) {
        host.close();
        return;
    }

    let title = gtk::Label::builder()
        .label("Notifications")
        .xalign(0.0)
        .hexpand(true)
        .build();
    title.add_css_class("heading");
    let read_all = gtk::Button::with_label("Mark all read");
    let clear = gtk::Button::with_label("Clear");
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    header.add_css_class("limux-panel-header");
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for button in [&read_all, &clear] {
        button.add_css_class("flat");
        actions.append(button);
    }
    header.append(&title);
    header.append(&actions);

    let list = gtk::ListBox::new();
    list.add_css_class("limux-panel-list");
    let placeholder = gtk::Label::new(Some("No notifications yet"));
    placeholder.add_css_class("limux-panel-empty");
    list.set_placeholder(Some(&placeholder));
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(MAX_LIST_HEIGHT)
        .child(&list)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&header);
    content.append(&scroll);

    read_all.connect_clicked({
        let state = Rc::downgrade(state);
        move |_| {
            if let Some(state) = state.upgrade() {
                mark_everything_read(&state);
            }
        }
    });
    clear.connect_clicked({
        let state = Rc::downgrade(state);
        move |_| {
            if let Some(state) = state.upgrade() {
                mark_everything_read(&state);
                state.borrow_mut().notification_log.entries.clear();
                refresh(&state);
            }
        }
    });
    list.connect_row_activated({
        let state = Rc::downgrade(state);
        move |_, row| {
            let entry_id = row.widget_name().parse().ok();
            if let Some((state, entry_id)) = state.upgrade().zip(entry_id) {
                open_entry(&state, entry_id);
            }
        }
    });

    let parts = PanelContent {
        list: list.downgrade(),
        actions: actions.downgrade(),
    };
    fill(state, &parts);
    state.borrow_mut().notification_content = Some(parts);
    let first = list.row_at_index(0).map(|row| row.upcast());
    host.open(PanelKind::Notifications, &content, first.as_ref());
}

fn fill(state: &State, content: &PanelContent) {
    let Some((list, actions)) = content.list.upgrade().zip(content.actions.upgrade()) else {
        return;
    };
    let entries = state.borrow().notification_log.entries.clone();
    let (open_workspaces, panes) = {
        let app_state = state.borrow();
        let workspaces = app_state.workspaces.iter();
        let ids: HashSet<_> = workspaces
            .clone()
            .map(|workspace| workspace.id.clone())
            .collect();
        let panes: Vec<_> = workspaces
            .flat_map(|workspace| workspace.split_container.panes())
            .collect();
        (ids, panes)
    };
    let open_tabs = open_tabs(&panes);
    actions.set_visible(!entries.is_empty());
    let focused_id = list.focus_child().map(|row| row.widget_name().to_string());

    let now = SystemTime::now();
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
    for entry in &entries {
        // The tab can have moved out of a workspace that was closed since.
        let reachable = open_workspaces.contains(&entry.workspace_id)
            || entry
                .tab_id
                .as_ref()
                .is_some_and(|tab_id| open_tabs.contains(tab_id));
        let row = build_row(entry, reachable, now);
        list.append(&row);
        if focused_id.as_deref() == Some(row.widget_name().as_str()) {
            row.grab_focus();
        }
    }
    if focused_id.is_some() && list.focus_child().is_none() {
        if let Some(first) = list.row_at_index(0) {
            first.grab_focus();
        }
    }
}

fn build_row(entry: &Entry, reachable: bool, now: SystemTime) -> gtk::ListBoxRow {
    let dot = gtk::Label::builder()
        .label("\u{25CF}")
        .valign(gtk::Align::Start)
        .opacity(if entry.unread { 1.0 } else { 0.0 })
        .build();
    dot.add_css_class("limux-notify-dot");

    let message = gtk::Label::builder()
        .label(&entry.message)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .lines(3)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    let age = now.duration_since(entry.at).unwrap_or_default();
    let source = gtk::Label::builder()
        .label(format!("{} · {}", entry.workspace_name, age_text(age)))
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    source.add_css_class("dim-label");
    source.add_css_class("caption");

    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
    text.set_hexpand(true);
    text.append(&message);
    text.append(&source);
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    content.append(&dot);
    content.append(&text);

    let row = gtk::ListBoxRow::builder()
        .child(&content)
        .name(entry.id.to_string())
        .sensitive(reachable)
        .build();
    if !reachable {
        row.set_tooltip_text(Some("This workspace was closed"));
    }
    row
}

fn age_text(age: std::time::Duration) -> String {
    let minutes = age.as_secs() / 60;
    match minutes {
        0 => "just now".to_string(),
        1..=59 => format!("{minutes} min ago"),
        60..=1439 => format!("{} h ago", minutes / 60),
        _ => format!("{} d ago", minutes / 1440),
    }
}

/// Go to the terminal that raised a notification, wherever its tab is now.
fn open_entry(state: &State, entry_id: u64) {
    let target = {
        let mut app_state = state.borrow_mut();
        let Some(entry) = app_state
            .notification_log
            .entries
            .iter_mut()
            .find(|entry| entry.id == entry_id)
        else {
            return;
        };
        entry.unread = false;
        (entry.workspace_id.clone(), entry.tab_id.clone())
    };
    let (workspace_id, tab_id) = target;
    let workspaces: Vec<_> = state
        .borrow()
        .workspaces
        .iter()
        .map(|workspace| (workspace.id.clone(), workspace.split_container.panes()))
        .collect();
    let current = tab_id.as_ref().and_then(|tab_id| {
        workspaces.iter().find_map(|(workspace_id, panes)| {
            let pane = panes
                .iter()
                .find(|pane| pane::tab_ids_in_pane(pane).contains(tab_id))?;
            Some((
                workspace_id.clone(),
                pane::unread_tabs_in_pane(pane)?.pane_id,
            ))
        })
    });
    let target = match current {
        Some((workspace_id, pane_id)) => DesktopNotificationTarget {
            workspace_id,
            pane_id: Some(pane_id),
            tab_id,
        },
        None => DesktopNotificationTarget {
            workspace_id,
            pane_id: None,
            tab_id: None,
        },
    };
    overlay_panel::close_open_panel(state);
    refresh(state);
    activate_desktop_notification_target(state, &target, None);
}

/// Clear the unread marks of every tab and workspace.
pub(super) fn mark_everything_read(state: &State) {
    let workspaces: Vec<_> = {
        let mut app_state = state.borrow_mut();
        app_state
            .workspaces
            .iter_mut()
            .map(|workspace| {
                workspace.unread = false;
                workspace.manual_unread = false;
                (workspace.id.clone(), workspace.split_container.panes())
            })
            .collect()
    };
    for (workspace_id, panes) in workspaces {
        for pane_widget in &panes {
            let unread = pane::unread_tabs_in_pane(pane_widget)
                .map(|pane| pane.unread)
                .unwrap_or_default();
            for (_, tab_id) in unread {
                pane::mark_tab_read_in_pane(pane_widget, &tab_id);
            }
        }
        sync_workspace_unread(state, &workspace_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn target(workspace: &str, tab: Option<&str>) -> DesktopNotificationTarget {
        DesktopNotificationTarget {
            workspace_id: workspace.to_string(),
            pane_id: None,
            tab_id: tab.map(str::to_string),
        }
    }

    fn messages(log: &NotificationLog) -> Vec<&str> {
        log.entries
            .iter()
            .map(|entry| entry.message.as_str())
            .collect()
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn newest_comes_first_and_a_repeat_moves_up() {
        let mut log = NotificationLog::default();
        let now = SystemTime::now();
        log.record(&target("w1", Some("a")), "One", "done", now);
        log.record(&target("w1", Some("b")), "One", "done", now);
        log.record(&target("w1", Some("a")), "One", "failed", now);
        assert_eq!(messages(&log), ["failed", "done", "done"]);

        log.record(&target("w1", Some("a")), "One", "done", now);
        assert_eq!(messages(&log), ["done", "failed", "done"]);
        assert_eq!(log.entries[0].tab_id.as_deref(), Some("a"));
        assert_eq!(log.entries[2].tab_id.as_deref(), Some("b"));
    }

    #[test]
    fn history_is_bounded() {
        let mut log = NotificationLog::default();
        for index in 0..MAX_ENTRIES + 5 {
            log.record(
                &target("w", Some("a")),
                "W",
                &index.to_string(),
                SystemTime::now(),
            );
        }
        assert_eq!(log.entries.len(), MAX_ENTRIES);
        assert_eq!(log.entries[0].message, (MAX_ENTRIES + 4).to_string());
    }

    #[test]
    fn reading_a_tab_reads_its_entries_for_good() {
        let mut log = NotificationLog::default();
        let now = SystemTime::now();
        log.record(&target("w1", Some("a")), "One", "first", now);
        log.record(&target("w2", None), "Two", "project", now);
        assert!(!log.mark_read_except(&set(&["a"]), &set(&["a"]), &set(&["w2"])));
        assert_eq!(log.unread_count(), 2);

        assert!(log.mark_read_except(&set(&["a"]), &set(&[]), &set(&["w2"])));
        assert_eq!(log.unread_count(), 1);

        log.record(&target("w1", Some("a")), "One", "second", now);
        log.mark_read_except(&set(&["a"]), &set(&["a"]), &set(&[]));
        let unread: Vec<_> = log
            .entries
            .iter()
            .filter(|entry| entry.unread)
            .map(|entry| entry.message.as_str())
            .collect();
        assert_eq!(unread, ["second"]);

        // Another tab keeps the workspace unread, but this one was closed.
        assert!(log.mark_read_except(&set(&["b"]), &set(&["b"]), &set(&["w1"])));
        assert_eq!(log.unread_count(), 0);
    }

    #[test]
    fn ages_use_the_largest_whole_unit() {
        assert_eq!(age_text(Duration::from_secs(59)), "just now");
        assert_eq!(age_text(Duration::from_secs(60)), "1 min ago");
        assert_eq!(age_text(Duration::from_secs(2 * 3600 + 5)), "2 h ago");
        assert_eq!(age_text(Duration::from_secs(3 * 86400)), "3 d ago");
    }
}
