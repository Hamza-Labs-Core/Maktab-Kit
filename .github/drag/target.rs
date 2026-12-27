// SPDX-License-Identifier: MPL-2.0
use maktab_kit::drops::{Drag, Listener};
use slint::{
    ComponentHandle,
    winit_030::{EventResult, WinitWindowAccessor},
};

slint::slint! {
    #[edition = "1.19"]
    export component Target inherits Window {
        title: "Kit drops";
        no-frame: true;
        width: 400px;
        height: 300px;
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = Target::new()?;
    let listener = Listener::new(&ui, |ui, event| match event {
        Drag::Over(Some(p)) => println!("over {:.0} {:.0}", p.x, p.y),
        Drag::Left => println!("left"),
        Drag::Dropped(files, Some(p)) => {
            assert_eq!(ui.window().scale_factor(), 2.);
            assert_eq!(
                files,
                std::env::args_os()
                    .skip(1)
                    .map(std::path::PathBuf::from)
                    .collect::<Vec<_>>()
            );
            println!("drop {:.0} {:.0}", p.x, p.y);
            slint::quit_event_loop().unwrap();
        }
        _ => panic!("missing drag position"),
    });
    ui.window().on_winit_window_event(move |_, event| {
        listener.hear(event);
        EventResult::Propagate
    });
    ui.run()
}
