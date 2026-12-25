//! The board's display and buzzer facts as the CLI sees them. Pure.
//!
//! The CLI answers `get buzzer`, `set buzzer` and `set display.rotate` from [`CliCaps`]; a flag
//! the firmware does not copy from the board table reads as absent (`??: buzzer`).

use embermesh::cli::CliCaps;

/// The panel facts the CLI needs from the board table.
#[derive(Clone, Copy, Debug)]
pub struct PanelFacts {
    /// The board has a buzzer.
    pub buzzer: bool,
    /// The light is manual (e-paper): a message never lights the screen by itself.
    pub manual_light: bool,
}

/// `caps` with the board's UI facts filled in. `display` is `Some` on a board with a TFT or
/// e-paper panel and `None` without one.
///
/// `display` is set wherever a panel exists; `display_rotate` stays off because no panel driver
/// here can rotate live (the CLI then says "this panel cannot rotate"). `buzzer` follows the
/// board's buzzer, which a board without a panel never has. `screen_wake` is set for a lit TFT only.
pub fn with_display(caps: CliCaps, display: Option<PanelFacts>) -> CliCaps {
    CliCaps {
        display: display.is_some(),
        buzzer: display.is_some_and(|p| p.buzzer),
        screen_wake: display.is_some_and(|p| !p.manual_light),
        ..caps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn panel(buzzer: bool, manual_light: bool) -> Option<PanelFacts> {
        Some(PanelFacts {
            buzzer,
            manual_light,
        })
    }

    #[test]
    fn board_with_buzzer_gets_the_buzzer_cap() {
        let caps = with_display(CliCaps::repeater(), panel(true, false));
        assert!(caps.buzzer);
        assert!(caps.display);
        assert!(!caps.display_rotate);
        assert!(caps.screen_wake);
    }

    #[test]
    fn panel_without_buzzer_gets_display_only() {
        let caps = with_display(CliCaps::repeater(), panel(false, false));
        assert!(caps.display);
        assert!(!caps.buzzer);
        assert!(caps.screen_wake);
    }

    #[test]
    fn manual_light_panel_has_no_screen_wake() {
        let caps = with_display(CliCaps::repeater(), panel(true, true));
        assert!(caps.display);
        assert!(!caps.screen_wake);
    }

    #[test]
    fn board_without_panel_gets_neither() {
        let caps = with_display(CliCaps::repeater(), None);
        assert!(!caps.display);
        assert!(!caps.buzzer);
        assert!(!caps.screen_wake);
    }
}
