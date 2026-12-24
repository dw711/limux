//! Starts a coordinator or a Claude Code team in a new workspace, from the
//! button at the bottom of the sidebar or from the command palette.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AgentLaunch {
    Coordinator,
    ClaudeTeam,
}

impl AgentLaunch {
    pub(super) const ALL: [Self; 2] = [Self::Coordinator, Self::ClaudeTeam];

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Coordinator => "Start Agent Coordinator",
            Self::ClaudeTeam => "Start Claude Code Team",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Coordinator => "Sends agents off into different folders",
            Self::ClaudeTeam => "Several sessions side by side in one folder",
        }
    }

    fn workspace_name(self) -> &'static str {
        match self {
            Self::Coordinator => "Coordinator",
            Self::ClaudeTeam => "Claude Code team",
        }
    }

    /// What the terminal of the new workspace runs. A terminal finds the agent
    /// where the user's shell does, which the app itself often cannot.
    fn command(self, limux: &str) -> String {
        let limux = limux_control::agent_sessions::shell_single_quote(limux);
        match self {
            Self::Coordinator => format!("{limux} coordinator start --here"),
            Self::ClaudeTeam => format!("{limux} claude-teams"),
        }
    }
}

/// Open a workspace in the folder of the current one, and start the agent.
pub(super) fn start(state: &State, launch: AgentLaunch) {
    let active = |state: &State| {
        let state = state.borrow();
        state.active_workspace().map(|workspace| {
            let folder = workspace.folder_path.clone();
            let folder = folder.or_else(|| workspace.cwd.borrow().clone());
            (workspace.id.clone(), workspace.root.clone(), folder)
        })
    };
    let before = active(state);
    let folder = before
        .as_ref()
        .and_then(|(_, _, folder)| folder.clone())
        .filter(|folder| Path::new(folder).is_dir())
        .or_else(|| Some(dirs::home_dir()?.to_string_lossy().into_owned()));
    let Some(folder) = folder else {
        return;
    };
    create_workspace_from_gui(state, launch.workspace_name(), &folder);
    let Some((id, root, _)) = active(state) else {
        return;
    };
    // The user's own hook can stand in for new workspaces.
    if before.is_some_and(|(before, _, _)| before == id) {
        return;
    }
    let command = launch.command(&crate::layout_state::limux_cli_executable());
    let (reply, _) = std::sync::mpsc::channel();
    send_response_after_terminal_command(
        "workspace.create",
        root,
        None,
        command,
        serde_json::Value::Null,
        reply,
    );
}

/// The button beside the bell, with a menu of what it can start.
pub(super) fn build_button() -> gtk::MenuButton {
    let popover = gtk::Popover::new();
    let button = gtk::MenuButton::builder()
        .icon_name("system-users-symbolic")
        .popover(&popover)
        .direction(gtk::ArrowType::Up)
        .focus_on_click(false)
        .tooltip_text("Start agents")
        .build();
    // The tooltip would cover the open menu.
    button.connect_active_notify(|button| button.set_has_tooltip(!button.is_active()));
    button.add_css_class("limux-sidebar-agents-btn");
    button.update_property(&[gtk::accessible::Property::Label("Start agents")]);
    button
}

pub(super) fn connect_button(button: &gtk::MenuButton, state: &State) {
    let Some(popover) = button.popover() else {
        return;
    };
    let entries = gtk::Box::new(gtk::Orientation::Vertical, 2);
    for launch in AgentLaunch::ALL {
        let title = gtk::Label::builder()
            .label(launch.title())
            .xalign(0.0)
            .build();
        let description = gtk::Label::builder()
            .label(launch.description())
            .xalign(0.0)
            .build();
        description.add_css_class("dim-label");
        description.add_css_class("caption");
        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.append(&title);
        text.append(&description);
        let entry = gtk::Button::builder().child(&text).build();
        entry.add_css_class("flat");
        let popover = popover.downgrade();
        let state = Rc::downgrade(state);
        entry.connect_clicked(move |_| {
            if let Some(popover) = popover.upgrade() {
                popover.popdown();
            }
            if let Some(state) = state.upgrade() {
                start(&state, launch);
            }
        });
        entries.append(&entry);
    }
    popover.set_child(Some(&entries));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_survive_an_unusual_install_path() {
        assert_eq!(
            AgentLaunch::Coordinator.command("/opt/my apps/limux"),
            "'/opt/my apps/limux' coordinator start --here"
        );
        assert_eq!(
            AgentLaunch::ClaudeTeam.command("limux"),
            "'limux' claude-teams"
        );
    }
}
