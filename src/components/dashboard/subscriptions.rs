use super::*;
use crate::models::senders;

pub(super) fn pending(button: &gtk::Button, pending: bool) {
    let label = button
        .child()
        .and_then(|content| content.last_child())
        .and_downcast::<gtk::Label>()
        .unwrap();
    label.set_text(if pending {
        "Unsubscribing…"
    } else {
        "Unsubscribe"
    });
    button.set_sensitive(!pending);
}

pub(super) fn with_actions(entry: &Entry, show_accounts: bool) -> (gtk::Box, gtk::FlowBox) {
    let widget = column("subscription-card");
    widget.set_spacing(10);
    let (name, address) = senders::identity(&entry.source.message);
    let display = if name.is_empty() { &address } else { &name };
    let lead = horizontal("subscription-lead", 12);
    let avatar = adw::Avatar::new(36, Some(display), true);
    avatar.set_valign(gtk::Align::Center);
    lead.append(&avatar);
    let identity = column("subscription-identity");
    identity.set_spacing(2);
    identity.set_valign(gtk::Align::Center);
    let title = label(display, "heading");
    title.set_tooltip_text(Some(display));
    identity.append(&title);
    let subtitle = label(&address, "subscription-address");
    subtitle.set_tooltip_text(Some(&if show_accounts {
        format!("{address} ({})", entry.source.account)
    } else {
        address.clone()
    }));
    identity.append(&subtitle);
    lead.append(&identity);
    widget.append(&lead);
    let actions = super::super::card_actions();
    widget.append(&actions);
    (widget, actions)
}
