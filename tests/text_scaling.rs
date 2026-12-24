//! GNOME's text scaling factor (Large Text) for sway's title and bar fonts.

mod common;

use common::{change, Daemon};

const INTERFACE: &str = "org.gnome.desktop.interface";

#[test]
fn text_scaling_factor_is_applied_at_startup_and_on_change() {
    let (sway, daemon) = Daemon::start(
        "text-scaling",
        "[org/gnome/desktop/interface]\n\
         text-scaling-factor=1.25\n",
    );
    sway.wait_for_startup();
    let commands = sway.commands();
    assert!(
        commands.contains(&"font_scale 1.25".to_string()),
        "sway got {commands:?}"
    );

    assert_eq!(
        change(
            &sway,
            &daemon,
            (INTERFACE, "text-scaling-factor", "1.5"),
            "font_scale"
        )
        .as_deref(),
        Some("font_scale 1.5")
    );
    // Back to normal size: sway goes back to the configured fonts
    assert_eq!(
        change(
            &sway,
            &daemon,
            (INTERFACE, "text-scaling-factor", "1.0"),
            "font_scale"
        )
        .as_deref(),
        Some("font_scale 1")
    );
}

#[test]
fn default_factor_is_sent_at_startup() {
    // A factor changed while the daemon was not running is undone in sway
    let (sway, _daemon) = Daemon::start("text-scaling-default", "");
    sway.wait_for_startup();
    let commands = sway.commands();
    assert!(
        commands.contains(&"font_scale 1".to_string()),
        "sway got {commands:?}"
    );
}
