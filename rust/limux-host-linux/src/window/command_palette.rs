//! Command palette: find and run a command, or go to a workspace or tab.

use super::agent_launcher::{self, AgentLaunch};
use super::overlay_panel::PanelKind;
use super::*;

const LIST_HEIGHT: i32 = 420;
/// Enough to scroll through; typing narrows further.
const MAX_ROWS: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Action {
    Shortcut(ShortcutCommand),
    OpenFolder,
    ConnectSsh,
    OpenSettings,
    RenameWorkspace,
    MarkAllRead,
    StartAgents(AgentLaunch),
    GoTo(DesktopNotificationTarget),
}

#[derive(Clone, Debug)]
struct Item {
    title: String,
    /// Dimmed text beside the title, also searched: a path or a workspace.
    detail: String,
    /// Shown at the end of the row: a key binding or what the entry is.
    hint: String,
    action: Action,
}

/// What the focused tab can do, taken before the palette takes the focus.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FocusedSurface {
    Terminal,
    Browser,
    Other,
}

pub(super) fn toggle(state: &State) {
    let host = state.borrow().panel_host.clone();
    if host.is_open(PanelKind::CommandPalette) {
        host.close();
        return;
    }
    // The focused tab is looked up through the focus, so give it back first.
    host.close();
    let items = Rc::new(collect_items(state));

    let entry = gtk::SearchEntry::builder()
        .placeholder_text("Search commands, workspaces and tabs")
        .hexpand(true)
        .build();
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header.add_css_class("limux-palette-header");
    header.append(&entry);

    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Browse);
    list.add_css_class("limux-panel-list");
    let placeholder = gtk::Label::new(Some("Nothing matches"));
    placeholder.add_css_class("limux-panel-empty");
    list.set_placeholder(Some(&placeholder));
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .max_content_height(LIST_HEIGHT)
        .child(&list)
        .build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    content.append(&header);
    content.append(&scroll);

    // Indices into `items` of the rows on show.
    let shown: Rc<RefCell<Vec<usize>>> = Rc::default();
    let show_matches = {
        let (items, shown) = (items.clone(), shown.clone());
        let (list, scroll) = (list.downgrade(), scroll.downgrade());
        move |query: &str| {
            let (Some(list), Some(scroll)) = (list.upgrade(), scroll.upgrade()) else {
                return;
            };
            while let Some(row) = list.row_at_index(0) {
                list.remove(&row);
            }
            let matches = search(&items, query);
            for &index in &matches {
                list.append(&build_row(&items[index]));
            }
            *shown.borrow_mut() = matches;
            list.select_row(list.row_at_index(0).as_ref());
            scroll.vadjustment().set_value(0.0);
        }
    };
    show_matches("");
    entry.connect_changed(move |entry| show_matches(&entry.text()));

    entry.connect_activate({
        let list = list.downgrade();
        move |_| {
            if let Some(row) = list.upgrade().and_then(|list| list.selected_row()) {
                row.emit_activate();
            }
        }
    });
    list.connect_row_activated({
        let state = Rc::downgrade(state);
        move |_, row| {
            let index = usize::try_from(row.index())
                .ok()
                .and_then(|row| shown.borrow().get(row).copied());
            if let Some((state, index)) = state.upgrade().zip(index) {
                run(&state, &items[index].action);
            }
        }
    });

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let list = list.downgrade();
        move |_, key, _, modifiers| {
            let ctrl = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let step = match key {
                gtk::gdk::Key::Down => 1,
                gtk::gdk::Key::Up => -1,
                gtk::gdk::Key::n if ctrl => 1,
                gtk::gdk::Key::p if ctrl => -1,
                gtk::gdk::Key::Page_Down => 8,
                gtk::gdk::Key::Page_Up => -8,
                _ => return glib::Propagation::Proceed,
            };
            if let Some(list) = list.upgrade() {
                move_selection(&list, step);
            }
            glib::Propagation::Stop
        }
    });
    entry.add_controller(keys);

    host.open(
        PanelKind::CommandPalette,
        &content,
        Some(entry.upcast_ref()),
    );
}

/// Single steps wrap around the ends; longer ones stop there.
fn next_selection(current: i32, step: i32, count: i32) -> i32 {
    let target = current + step;
    if step.abs() == 1 {
        target.rem_euclid(count)
    } else {
        target.clamp(0, count - 1)
    }
}

fn move_selection(list: &gtk::ListBox, step: i32) {
    // The children of the list also include its placeholder.
    let count = (0..)
        .take_while(|&index| list.row_at_index(index).is_some())
        .count() as i32;
    if count == 0 {
        return;
    }
    let current = list.selected_row().map_or(0, |row| row.index());
    let Some(row) = list.row_at_index(next_selection(current, step, count)) else {
        return;
    };
    list.select_row(Some(&row));
    // The focus stays in the entry, so the list does not scroll by itself.
    let scroll = list
        .ancestor(gtk::ScrolledWindow::static_type())
        .and_downcast::<gtk::ScrolledWindow>();
    if let Some((scroll, bounds)) = scroll.zip(row.compute_bounds(list)) {
        let top = f64::from(bounds.y());
        scroll
            .vadjustment()
            .clamp_page(top, top + f64::from(bounds.height()));
    }
}

fn build_row(item: &Item) -> gtk::ListBoxRow {
    let title = gtk::Label::builder()
        .label(&item.title)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();
    let detail = gtk::Label::builder()
        .label(&item.detail)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::Start)
        .build();
    let hint = gtk::Label::builder().label(&item.hint).build();
    for label in [&detail, &hint] {
        label.add_css_class("dim-label");
        label.add_css_class("caption");
    }
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    content.append(&title);
    content.append(&detail);
    content.append(&hint);
    gtk::ListBoxRow::builder()
        .child(&content)
        .focusable(false)
        .build()
}

fn collect_items(state: &State) -> Vec<Item> {
    let mut items = destination_items(state);
    let focused = match focused_shortcut_target(state) {
        pane::FocusedShortcutTarget::Terminal(_) => FocusedSurface::Terminal,
        pane::FocusedShortcutTarget::Browser(_) => FocusedSurface::Browser,
        _ => FocusedSurface::Other,
    };
    let extra = [
        ("Open Folder as Workspace", Action::OpenFolder),
        ("Connect via SSH", Action::ConnectSsh),
        ("Rename Workspace", Action::RenameWorkspace),
        ("Mark All Notifications Read", Action::MarkAllRead),
        ("Open Settings", Action::OpenSettings),
    ];
    items.extend(extra.into_iter().map(|(title, action)| Item {
        title: title.to_string(),
        detail: String::new(),
        hint: String::new(),
        action,
    }));
    items.extend(AgentLaunch::ALL.map(|launch| Item {
        title: launch.title().to_string(),
        detail: String::new(),
        hint: String::new(),
        action: Action::StartAgents(launch),
    }));
    items.extend(shortcut_items(&state.borrow().shortcuts, focused));
    items
}

/// Workspaces in sidebar order, then the tabs of workspaces with several,
/// without the workspace and tab in use.
fn destination_items(state: &State) -> Vec<Item> {
    let current_tab = find_focused_pane(state)
        .and_then(|(_, pane_widget)| pane::active_tab_in_pane(&pane_widget));
    let home = dirs::home_dir();
    let app_state = state.borrow();
    let mut workspaces = Vec::new();
    let mut tabs = Vec::new();
    for (index, workspace) in app_state.workspaces.iter().enumerate() {
        if index != app_state.active_idx {
            workspaces.push(Item {
                title: workspace.name.clone(),
                detail: workspace
                    .folder_path
                    .as_deref()
                    .map(|path| abbreviate_path(path, home.as_deref()))
                    .unwrap_or_default(),
                hint: "Workspace".to_string(),
                action: Action::GoTo(DesktopNotificationTarget {
                    workspace_id: workspace.id.clone(),
                    pane_id: None,
                    tab_id: None,
                }),
            });
        }
        let surfaces = pane::surface_summaries_for_widgets(&workspace.split_container.panes());
        if surfaces.len() > 1 {
            let others = surfaces
                .into_iter()
                .filter(|surface| Some(&surface.tab_id) != current_tab.as_ref());
            tabs.extend(others.map(|surface| Item {
                title: surface.title,
                detail: workspace.name.clone(),
                hint: "Tab".to_string(),
                action: Action::GoTo(DesktopNotificationTarget {
                    workspace_id: workspace.id.clone(),
                    pane_id: Some(surface.pane_id),
                    tab_id: Some(surface.tab_id),
                }),
            }));
        }
    }
    workspaces.append(&mut tabs);
    workspaces
}

/// Every command with a shortcut slot that applies to the focused tab.
fn shortcut_items(shortcuts: &ResolvedShortcutConfig, focused: FocusedSurface) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    for shortcut in &shortcuts.shortcuts {
        let definition = shortcut.definition;
        if !is_offered(definition.command) || !applies_to(definition, focused) {
            continue;
        }
        let action = Action::Shortcut(definition.command);
        // Two slots can run the same command.
        if items.iter().any(|item| item.action == action) {
            continue;
        }
        items.push(Item {
            title: definition.label.to_string(),
            detail: String::new(),
            hint: shortcut.display_label().unwrap_or_default(),
            action,
        });
    }
    items
}

/// Workspaces are listed by name, so their numbered shortcuts add nothing.
fn is_offered(command: ShortcutCommand) -> bool {
    !matches!(
        command,
        ShortcutCommand::ToggleCommandPalette
            | ShortcutCommand::ActivateWorkspace1
            | ShortcutCommand::ActivateWorkspace2
            | ShortcutCommand::ActivateWorkspace3
            | ShortcutCommand::ActivateWorkspace4
            | ShortcutCommand::ActivateWorkspace5
            | ShortcutCommand::ActivateWorkspace6
            | ShortcutCommand::ActivateWorkspace7
            | ShortcutCommand::ActivateWorkspace8
            | ShortcutCommand::ActivateLastWorkspace
    )
}

fn applies_to(definition: &shortcut_config::ShortcutDefinition, focused: FocusedSurface) -> bool {
    use shortcut_config::ShortcutScope;
    match definition.scope {
        ShortcutScope::AppGlobal | ShortcutScope::Window => true,
        // Opens a blank page when no browser is focused.
        _ if definition.command == ShortcutCommand::OpenBrowserInSplit => true,
        ShortcutScope::FocusedTerminal => focused == FocusedSurface::Terminal,
        ShortcutScope::FocusedBrowser => focused == FocusedSurface::Browser,
        ShortcutScope::FocusedSurface => focused != FocusedSurface::Other,
    }
}

/// Indices of the matching items, best first; all in order without a query.
fn search(items: &[Item], query: &str) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut matches: Vec<(u32, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| Some((score(item, &words)?, index)))
        .collect();
    matches.sort_by_key(|&(score, index)| (std::cmp::Reverse(score), index));
    matches
        .into_iter()
        .map(|(_, index)| index)
        .take(MAX_ROWS)
        .collect()
}

/// Every word has to match somewhere. A title counts more than a detail.
fn score(item: &Item, words: &[String]) -> Option<u32> {
    let title = item.title.to_lowercase();
    let detail = item.detail.to_lowercase();
    words.iter().try_fold(0, |total, word| {
        let in_title = word_score(&title, word).map(|score| score * 2);
        let in_detail = detail.contains(word.as_str()).then_some(3);
        Some(total + in_title.max(in_detail)?)
    })
}

fn word_score(text: &str, word: &str) -> Option<u32> {
    if text.starts_with(word) {
        return Some(6);
    }
    let starts_a_word = text
        .split(|c: char| !c.is_alphanumeric())
        .any(|part| part.starts_with(word));
    if starts_a_word {
        return Some(5);
    }
    if text.contains(word) {
        return Some(3);
    }
    // Letters in order, such as "spr" for "Split Right".
    let mut letters = text.chars();
    word.chars()
        .all(|wanted| letters.any(|letter| letter == wanted))
        .then_some(1)
}

fn run(state: &State, action: &Action) {
    // Commands act on the focused pane, so give it the focus back first.
    overlay_panel::close_open_panel(state);
    match action {
        Action::Shortcut(command) => {
            dispatch_shortcut_command(state, *command);
        }
        Action::OpenFolder => show_workspace_path_dialog(state),
        Action::ConnectSsh => show_ssh_dialog(state),
        Action::OpenSettings => open_settings_dialog(state),
        Action::RenameWorkspace => {
            let workspace_id = state
                .borrow()
                .active_workspace()
                .map(|workspace| workspace.id.clone());
            if let Some(workspace_id) = workspace_id {
                begin_workspace_inline_rename(state, &workspace_id);
            }
        }
        Action::MarkAllRead => notification_panel::mark_everything_read(state),
        Action::StartAgents(launch) => agent_launcher::start(state, *launch),
        Action::GoTo(target) => activate_desktop_notification_target(state, target, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<Item> {
        let shortcuts = shortcut_config::default_shortcuts();
        shortcut_items(&shortcuts, FocusedSurface::Terminal)
    }

    fn titles(items: &[Item], query: &str) -> Vec<String> {
        search(items, query)
            .into_iter()
            .map(|index| items[index].title.clone())
            .collect()
    }

    #[test]
    fn better_matches_come_first() {
        let items = items();
        assert_eq!(titles(&items, "split r")[0], "Split Right");
        assert_eq!(titles(&items, "RIGHT split")[0], "Split Right");
        assert_eq!(titles(&items, "sprt")[0], "Split Right");
        assert_eq!(titles(&items, "find")[0], "Find");
        assert_eq!(titles(&items, "zoom")[0], "Toggle Focused Pane Zoom");
        assert!(titles(&items, "zzz").is_empty());
        assert_eq!(titles(&items, "  ").len(), items.len());
    }

    #[test]
    fn details_match_but_rank_below_titles() {
        let item = |title: &str, detail: &str| Item {
            title: title.to_string(),
            detail: detail.to_string(),
            hint: String::new(),
            action: Action::OpenSettings,
        };
        let items = [item("notes", "~/code/api"), item("api", "~/work")];
        assert_eq!(titles(&items, "api"), ["api", "notes"]);
        assert_eq!(titles(&items, "notes code"), ["notes"]);
    }

    #[test]
    fn only_commands_for_the_focused_tab_are_listed_once() {
        let shortcuts = shortcut_config::default_shortcuts();
        let titles = |focused| {
            shortcut_items(&shortcuts, focused)
                .into_iter()
                .map(|item| item.title)
                .collect::<Vec<_>>()
        };
        let terminal = titles(FocusedSurface::Terminal);
        assert!(terminal.contains(&"Terminal Copy".to_string()));
        assert!(terminal.contains(&"Find".to_string()));
        assert!(!terminal.contains(&"Browser Back".to_string()));
        assert!(terminal.contains(&"Open Browser In Split".to_string()));
        let new_terminals = terminal
            .iter()
            .filter(|title| title.starts_with("New Terminal"))
            .count();
        assert_eq!(new_terminals, 1);

        let browser = titles(FocusedSurface::Browser);
        assert!(browser.contains(&"Browser Back".to_string()));
        assert!(!browser.contains(&"Terminal Copy".to_string()));
        assert!(!titles(FocusedSurface::Other).contains(&"Find".to_string()));
    }

    #[test]
    #[ignore = "requires GTK; exercised by xvfb-smoke-test.sh"]
    fn up_from_the_first_row_reaches_the_last() {
        gtk::init().expect("initialize GTK");
        let list = gtk::ListBox::new();
        list.set_placeholder(Some(&gtk::Label::new(Some("empty"))));
        move_selection(&list, 1);
        assert!(list.selected_row().is_none());
        for item in items().iter().take(3) {
            list.append(&build_row(item));
        }
        list.select_row(list.row_at_index(0).as_ref());
        move_selection(&list, -1);
        assert_eq!(list.selected_row().map(|row| row.index()), Some(2));
        move_selection(&list, 1);
        assert_eq!(list.selected_row().map(|row| row.index()), Some(0));
    }

    #[test]
    fn selection_wraps_by_line_and_stops_by_page() {
        assert_eq!(next_selection(0, -1, 5), 4);
        assert_eq!(next_selection(4, 1, 5), 0);
        assert_eq!(next_selection(3, 8, 5), 4);
        assert_eq!(next_selection(3, -8, 5), 0);
    }
}
