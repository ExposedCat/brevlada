use crate::theme;
use gtk::{glib, prelude::*, subclass::prelude::*};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct MessageHeader;

    #[glib::object_subclass]
    impl ObjectSubclass for MessageHeader {
        const NAME: &'static str = "BrevladaMessageHeader";
        type Type = super::MessageHeader;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for MessageHeader {
        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for MessageHeader {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let header = self.obj();
            if orientation == gtk::Orientation::Horizontal {
                let (min, nat) = header.horizontal_measure();
                return (min, nat, -1, -1);
            }
            let width = if for_size < 0 {
                header.horizontal_measure().1
            } else {
                for_size
            };
            let height = header.arrangement(width).1;
            (height, height, -1, -1)
        }

        fn size_allocate(&self, width: i32, _height: i32, _baseline: i32) {
            let header = self.obj();
            let rtl = header.direction() == gtk::TextDirection::Rtl;
            for (child, mut allocation) in header.arrangement(width).0 {
                if rtl {
                    allocation.set_x(width - allocation.x() - allocation.width());
                }
                child.size_allocate(&allocation, -1);
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let mut child = self.obj().first_child();
            while let Some(widget) = child {
                child = widget.next_sibling();
                if widget.get_visible() {
                    self.obj().snapshot_child(&widget, snapshot);
                }
            }
        }
    }
}

glib::wrapper! {
    pub struct MessageHeader(ObjectSubclass<imp::MessageHeader>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl MessageHeader {
    pub fn new(
        identity: &impl IsA<gtk::Widget>,
        actions: &impl IsA<gtk::Widget>,
        unsubscribe: &impl IsA<gtk::Widget>,
        metadata: &impl IsA<gtk::Widget>,
    ) -> Self {
        let widget: Self = glib::Object::builder()
            .property("hexpand", true)
            .property("vexpand", false)
            .property("valign", gtk::Align::Start)
            .build();
        widget.add_css_class("message-header");
        identity.set_parent(&widget);
        actions.set_parent(&widget);
        unsubscribe.set_parent(&widget);
        metadata.set_parent(&widget);
        widget
    }

    fn parts(&self) -> Option<[gtk::Widget; 4]> {
        let identity = self.first_child()?;
        let actions = identity.next_sibling()?;
        let unsubscribe = actions.next_sibling()?;
        let metadata = unsubscribe.next_sibling()?;
        Some([identity, actions, unsubscribe, metadata])
    }

    fn horizontal_measure(&self) -> (i32, i32) {
        let Some([identity, actions, unsubscribe, metadata]) = self.parts() else {
            return (0, 0);
        };
        let (id_min, id_nat) = measure_width(&identity);
        let (act_min, act_nat) = visible_width(&actions);
        let (unsub_min, unsub_nat) = visible_width(&unsubscribe);
        let (meta_min, meta_nat) = visible_width(&metadata);
        let min = id_min.max(act_min).max(unsub_min).max(meta_min);
        let right = cluster_width(&[act_nat, unsub_nat, meta_nat], theme::SPACING);
        let nat = if right > 0 {
            id_nat + theme::SPACING + right
        } else {
            id_nat
        };
        (min, nat.max(min))
    }

    fn arrangement(&self, width: i32) -> (Vec<(gtk::Widget, gtk::Allocation)>, i32) {
        let Some([identity, actions, unsubscribe, metadata]) = self.parts() else {
            return (Vec::new(), 0);
        };
        let width = width.max(0);
        let h_gap = theme::SPACING;
        let v_gap = theme::SMALL_SPACING;
        let (id_min, id_nat) = measure_width(&identity);
        let (act_min, act_nat) = visible_width(&actions);
        let (unsub_min, unsub_nat) = visible_width(&unsubscribe);
        let (meta_min, meta_nat) = visible_width(&metadata);

        let right_nat = cluster_width(&[act_nat, unsub_nat, meta_nat], h_gap);
        let id_comfort = id_nat.min(theme::MESSAGE_HEADER_IDENTITY_WIDTH).max(id_min);
        let single_row_needed = if right_nat > 0 {
            id_comfort + h_gap + right_nat
        } else {
            id_comfort
        };

        let mut allocations = Vec::with_capacity(4);
        if width >= single_row_needed {
            let id_w = if right_nat > 0 {
                (width - h_gap - right_nat).max(id_min)
            } else {
                width.max(id_min)
            };
            let id_h = measure_height(&identity, id_w);
            let mut right_items = Vec::with_capacity(3);
            for (widget, w) in [
                (&actions, act_nat),
                (&unsubscribe, unsub_nat),
                (&metadata, meta_nat),
            ] {
                if w > 0 {
                    right_items.push((widget.clone(), w, measure_height(widget, w)));
                }
            }
            let row_h = right_items.iter().map(|(_, _, h)| *h).fold(id_h, i32::max);
            allocations.push((
                identity,
                gtk::Allocation::new(0, (row_h - id_h) / 2, id_w, id_h),
            ));
            let mut x = width - right_nat;
            for (widget, w, h) in right_items {
                allocations.push((widget, gtk::Allocation::new(x, (row_h - h) / 2, w, h)));
                x += w + h_gap;
            }
            return (allocations, row_h);
        }

        let mut y = 0;
        if meta_nat > 0 && width >= id_min + h_gap + meta_nat {
            let id_w = (width - h_gap - meta_nat).max(id_min);
            let id_h = measure_height(&identity, id_w);
            let meta_h = measure_height(&metadata, meta_nat);
            let row_h = id_h.max(meta_h);
            allocations.push((
                identity,
                gtk::Allocation::new(0, y + (row_h - id_h) / 2, id_w, id_h),
            ));
            allocations.push((
                metadata,
                gtk::Allocation::new(width - meta_nat, y + (row_h - meta_h) / 2, meta_nat, meta_h),
            ));
            y += row_h;
        } else {
            let id_w = width.max(id_min);
            let id_h = measure_height(&identity, id_w);
            allocations.push((identity, gtk::Allocation::new(0, y, id_w, id_h)));
            y += id_h;
            if meta_nat > 0 {
                let meta_w = meta_nat.min(width).max(meta_min);
                let meta_h = measure_height(&metadata, meta_w);
                y += v_gap;
                allocations.push((metadata, gtk::Allocation::new(0, y, meta_w, meta_h)));
                y += meta_h;
            }
        }

        match (act_nat > 0, unsub_nat > 0) {
            (true, true) if act_nat + h_gap + unsub_nat <= width => {
                y += v_gap;
                let act_h = measure_height(&actions, act_nat);
                let unsub_h = measure_height(&unsubscribe, unsub_nat);
                let row_h = act_h.max(unsub_h);
                allocations.push((
                    actions,
                    gtk::Allocation::new(0, y + (row_h - act_h) / 2, act_nat, act_h),
                ));
                allocations.push((
                    unsubscribe,
                    gtk::Allocation::new(
                        width - unsub_nat,
                        y + (row_h - unsub_h) / 2,
                        unsub_nat,
                        unsub_h,
                    ),
                ));
                y += row_h;
            }
            (show_act, show_unsub) => {
                if show_act {
                    y += v_gap;
                    let act_w = act_nat.min(width).max(act_min);
                    let act_h = measure_height(&actions, act_w);
                    allocations.push((actions, gtk::Allocation::new(0, y, act_w, act_h)));
                    y += act_h;
                }
                if show_unsub {
                    y += v_gap;
                    let unsub_w = unsub_nat.min(width).max(unsub_min);
                    let unsub_h = measure_height(&unsubscribe, unsub_w);
                    allocations.push((unsubscribe, gtk::Allocation::new(0, y, unsub_w, unsub_h)));
                    y += unsub_h;
                }
            }
        }

        (allocations, y)
    }
}

fn measure_width(widget: &gtk::Widget) -> (i32, i32) {
    let (min, nat, _, _) = widget.measure(gtk::Orientation::Horizontal, -1);
    (min, nat)
}

fn visible_width(widget: &gtk::Widget) -> (i32, i32) {
    if widget.get_visible() {
        measure_width(widget)
    } else {
        (0, 0)
    }
}

fn measure_height(widget: &gtk::Widget, width: i32) -> i32 {
    let (min, nat, _, _) = widget.measure(gtk::Orientation::Vertical, width);
    nat.max(min)
}

fn cluster_width(widths: &[i32], gap: i32) -> i32 {
    let mut total = 0;
    let mut count = 0;
    for &width in widths {
        if width > 0 {
            if count > 0 {
                total += gap;
            }
            total += width;
            count += 1;
        }
    }
    total
}
