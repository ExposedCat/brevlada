use super::*;
use gtk::gio;

impl State {
    pub(super) fn install_external(self: &Rc<Self>, app: &adw::Application) {
        let action = gio::SimpleAction::new(
            "compose-external",
            Some(&Vec::<String>::static_variant_type()),
        );
        let weak = Rc::downgrade(self);
        action.connect_activate(move |_, value| {
            let Some(state) = weak.upgrade() else { return };
            let Some(args) = value.and_then(|value| value.get::<Vec<String>>()) else {
                return;
            };
            match crate::external::Request::parse(&args) {
                Ok(request) => {
                    state.external_requests.borrow_mut().push(request);
                    state.open_external();
                }
                Err(error) => state.toast.add_toast(adw::Toast::new(&error)),
            }
        });
        app.add_action(&action);
    }

    pub(super) fn open_external(self: &Rc<Self>) {
        if self.external_requests.borrow().is_empty() {
            return;
        }
        if self.account.borrow().is_none() {
            let mut accounts: Vec<_> = self
                .folder_boxes
                .borrow()
                .values()
                .map(|(account, _)| account.clone())
                .collect();
            accounts.sort_by(|left, right| left.email.cmp(&right.email));
            let Some(account) = accounts.into_iter().next() else {
                return;
            };
            self.select(account, "INBOX".into());
        }
        self.content_stack.set_visible_child_name("mail");
        self.dashboard_button
            .unset_state_flags(gtk::StateFlags::CHECKED);
        let requests = std::mem::take(&mut *self.external_requests.borrow_mut());
        for request in requests {
            if let Some(compose) = self.new_composer(&request.to, None) {
                compose.external(&request);
            }
        }
    }
}
