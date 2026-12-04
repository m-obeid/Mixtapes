//! The player bar's row: song on the left, controls on the right, and the
//! transport between them. `centered` slides the transport from beside the
//! controls (0.0) to the middle of the row (1.0), so the move can animate (#176).

use std::cell::Cell;

use gtk::{glib, prelude::*, subclass::prelude::*};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct BarRow {
        pub song: glib::WeakRef<gtk::Widget>,
        pub transport: glib::WeakRef<gtk::Widget>,
        pub controls: glib::WeakRef<gtk::Widget>,
        pub spacing: Cell<i32>,
        pub centered: Cell<f64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for BarRow {
        const NAME: &'static str = "MixtapesBarRow";
        type Type = super::BarRow;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for BarRow {
        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl BarRow {
        fn children(&self) -> [Option<gtk::Widget>; 3] {
            [self.song.upgrade(), self.transport.upgrade(), self.controls.upgrade()].map(|w| w.filter(|w| w.should_layout()))
        }
    }

    impl WidgetImpl for BarRow {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::ConstantSize
        }

        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            let children: Vec<gtk::Widget> = self.children().into_iter().flatten().collect();
            let sizes = children.iter().map(|c| c.measure(orientation, -1));
            if orientation == gtk::Orientation::Horizontal {
                let gaps = self.spacing.get() * (children.len() as i32 - 1).max(0);
                let (min, nat) = sizes.fold((gaps, gaps), |(min, nat), (m, n, _, _)| (min + m, nat + n));
                (min, nat, -1, -1)
            } else {
                let (min, nat) = sizes.fold((0, 0), |(min, nat), (m, n, _, _)| (min.max(m), nat.max(n)));
                (min, nat, -1, -1)
            }
        }

        fn size_allocate(&self, width: i32, height: i32, _baseline: i32) {
            let [song, transport, controls] = self.children();
            let spacing = self.spacing.get();
            let nat = |w: &Option<gtk::Widget>| w.as_ref().map_or((0, 0), |w| {
                let (min, nat, _, _) = w.measure(gtk::Orientation::Horizontal, -1);
                (min, nat)
            });
            let (controls_min, controls_nat) = nat(&controls);
            let controls_w = controls_nat.min(width).max(controls_min.min(width));
            let controls_x = width - controls_w;
            let (_, transport_w) = nat(&transport);
            let (song_min, _) = nat(&song);

            // Beside the controls, or centered in the row; never over the controls or the song.
            let beside = controls_x - spacing - transport_w;
            let middle = (width - transport_w) / 2;
            let t = self.centered.get().clamp(0.0, 1.0);
            let transport_x = (beside as f64 + (middle - beside) as f64 * t).round() as i32;
            let transport_x = transport_x.min(beside).max(song_min + spacing);

            if let Some(song) = &song {
                song.size_allocate(&gtk::Allocation::new(0, 0, (transport_x - spacing).max(song_min), height), -1);
            }
            if let Some(transport) = &transport {
                transport.size_allocate(&gtk::Allocation::new(transport_x, 0, transport_w, height), -1);
            }
            if let Some(controls) = &controls {
                controls.size_allocate(&gtk::Allocation::new(controls_x, 0, controls_w, height), -1);
            }
        }
    }
}

glib::wrapper! {
    pub struct BarRow(ObjectSubclass<imp::BarRow>) @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl BarRow {
    pub fn new(song: &impl IsA<gtk::Widget>, transport: &impl IsA<gtk::Widget>, controls: &impl IsA<gtk::Widget>, spacing: i32) -> Self {
        let row: Self = glib::Object::builder().property("hexpand", true).build();
        let imp = row.imp();
        for (slot, child) in [(&imp.song, song.upcast_ref()), (&imp.transport, transport.upcast_ref()), (&imp.controls, controls.upcast_ref())] {
            child.set_parent(&row);
            slot.set(Some(child));
        }
        imp.spacing.set(spacing);
        row
    }

    pub fn set_spacing(&self, spacing: i32) {
        self.imp().spacing.set(spacing);
        self.queue_resize();
    }

    /// 0.0 keeps the transport beside the controls, 1.0 centers it.
    pub fn centered(&self) -> f64 {
        self.imp().centered.get()
    }

    pub fn set_centered(&self, centered: f64) {
        self.imp().centered.set(centered);
        self.queue_allocate();
    }
}
