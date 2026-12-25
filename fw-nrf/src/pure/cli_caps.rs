//! The board's display and buzzer facts as the CLI sees them. Pure.
//!
//! The CLI answers `get buzzer`, `set buzzer` and `set display.rotate` from [`CliCaps`]; a flag
//! the firmware does not copy from the board table reads as absent (`??: buzzer`).

use embermesh::cli::CliCaps;

/// `caps` with the board's UI facts filled in. `display` is `Some(has_buzzer)` on a board with a
/// TFT or e-paper panel and `None` without one.
///
/// `display` is set wherever a panel exists; `display_rotate` stays off because no panel driver
/// here can rotate live (the CLI then says "this panel cannot rotate"). `buzzer` follows the
/// board's buzzer, which a board without a panel never has. `screen_wake` is set with a panel.
pub fn with_display(caps: CliCaps, display: Option<bool>) -> CliCaps {
    CliCaps {
        display: display.is_some(),
        buzzer: display.unwrap_or(false),
        screen_wake: display.is_some(),
        ..caps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_with_buzzer_gets_the_buzzer_cap() {
        let caps = with_display(CliCaps::repeater(), Some(true));
        assert!(caps.buzzer);
        assert!(caps.display);
        assert!(!caps.display_rotate);
        assert!(caps.screen_wake);
    }

    #[test]
    fn panel_without_buzzer_gets_display_only() {
        let caps = with_display(CliCaps::repeater(), Some(false));
        assert!(caps.display);
        assert!(!caps.buzzer);
        assert!(caps.screen_wake);
    }

    #[test]
    fn board_without_panel_gets_neither() {
        let caps = with_display(CliCaps::repeater(), None);
        assert!(!caps.display);
        assert!(!caps.buzzer);
        assert!(!caps.screen_wake);
    }
}
