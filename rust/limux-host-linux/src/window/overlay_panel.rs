//! A card shown over the window contents, such as the notifications panel.
//!
//! It is a child of the window rather than a popover or a second toplevel, so
//! it does not depend on compositor grabs or on how a tiling window manager
//! places dialogs. One panel is open at a time.

use super::*;

const CARD_CSS_CLASS: &str = "limux-panel-card";
const CARD_WIDTH: i32 = 560;
const CARD_TOP_MARGIN: i32 = 64;
const CARD_MARGIN: i32 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PanelKind {
    Notifications,
    CommandPalette,
}

struct OpenPanel {
    kind: PanelKind,
    scrim: gtk::Box,
    card: gtk::Box,
    previous_focus: Option<glib::WeakRef<gtk::Widget>>,
}

/// The window contents plus room for a panel above them.
pub(super) struct PanelHost {
    overlay: gtk::Overlay,
    open: RefCell<Option<OpenPanel>>,
}

impl PanelHost {
    pub(super) fn new(contents: &impl IsA<gtk::Widget>) -> Rc<Self> {
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(contents));
        // Alignment and a width request would cut the card off in a window
        // narrower than the card.
        overlay.connect_get_child_position(|overlay, child| {
            child
                .has_css_class(CARD_CSS_CLASS)
                .then(|| card_position(overlay, child))
        });
        Rc::new(Self {
            overlay,
            open: RefCell::new(None),
        })
    }

    pub(super) fn widget(&self) -> &gtk::Overlay {
        &self.overlay
    }

    pub(super) fn is_open(&self, kind: PanelKind) -> bool {
        self.open
            .borrow()
            .as_ref()
            .is_some_and(|panel| panel.kind == kind)
    }

    /// Show `content` in a card and move the keyboard focus to `focus`, or to
    /// the card itself so that Escape works in a panel with nothing to focus.
    pub(super) fn open(
        self: &Rc<Self>,
        kind: PanelKind,
        content: &impl IsA<gtk::Widget>,
        focus: Option<&gtk::Widget>,
    ) {
        self.close();

        let previous_focus = self
            .overlay
            .root()
            .and_then(|root| root.focus())
            .map(|widget| widget.downgrade());

        let scrim = gtk::Box::new(gtk::Orientation::Vertical, 0);
        scrim.add_css_class("limux-panel-scrim");
        let click = gtk::GestureClick::new();
        click.set_button(0);
        let host = Rc::downgrade(self);
        click.connect_pressed(move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let Some(host) = host.upgrade() {
                host.close();
            }
        });
        scrim.add_controller(click);

        let card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .overflow(gtk::Overflow::Hidden)
            .focusable(true)
            .build();
        card.add_css_class(CARD_CSS_CLASS);
        card.append(content);
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let host = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key != gtk::gdk::Key::Escape {
                return glib::Propagation::Proceed;
            }
            if let Some(host) = host.upgrade() {
                host.close();
            }
            glib::Propagation::Stop
        });
        card.add_controller(keys);

        self.overlay.add_overlay(&scrim);
        self.overlay.add_overlay(&card);
        // Keeps Tab, and terminals that take the focus back, out of the
        // contents while the panel is open.
        self.set_contents_focusable(false);
        *self.open.borrow_mut() = Some(OpenPanel {
            kind,
            scrim,
            card: card.clone(),
            previous_focus,
        });
        if !focus.is_some_and(|widget| widget.grab_focus()) {
            card.grab_focus();
        }
    }

    /// Close the panel, if any, and give the focus back to where it was.
    pub(super) fn close(&self) {
        let Some(panel) = self.open.borrow_mut().take() else {
            return;
        };
        self.set_contents_focusable(true);
        let previous = panel
            .previous_focus
            .and_then(|widget| widget.upgrade())
            .filter(|widget| widget.is_mapped());
        if let Some(previous) = previous {
            previous.grab_focus();
        }
        self.overlay.remove_overlay(&panel.card);
        self.overlay.remove_overlay(&panel.scrim);
    }

    fn set_contents_focusable(&self, focusable: bool) {
        if let Some(contents) = self.overlay.child() {
            contents.set_can_focus(focusable);
        }
    }
}

/// Centred near the top, as wide as the window allows up to `CARD_WIDTH`.
fn card_position(overlay: &gtk::Overlay, card: &gtk::Widget) -> gtk::gdk::Rectangle {
    let (min_width, _, _, _) = card.measure(gtk::Orientation::Horizontal, -1);
    let width = CARD_WIDTH
        .min(overlay.width() - 2 * CARD_MARGIN)
        .max(min_width);
    let (min_height, natural_height, _, _) = card.measure(gtk::Orientation::Vertical, width);
    let height = natural_height
        .min(overlay.height() - CARD_TOP_MARGIN - CARD_MARGIN)
        .max(min_height);
    let x = (overlay.width() - width) / 2;
    gtk::gdk::Rectangle::new(x.max(0), CARD_TOP_MARGIN, width, height)
}

/// Close whichever panel is open before a command acts on the contents.
pub(super) fn close_open_panel(state: &State) {
    let host = state.borrow().panel_host.clone();
    host.close();
}
