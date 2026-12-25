pub mod backend;
pub mod config;
pub mod graphics;
pub mod input;
pub mod layout;
pub mod terminal;
pub mod ui;
pub mod update;

/// Keep presentation text single-line and prevent terminal and bidi controls
/// from leaking out of server metadata, grid cells, titles and error messages.
pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|&c| printable(c) && c != '\u{10eeee}')
        .take(512)
        .collect()
}
fn printable(c: char) -> bool {
    !c.is_control()
        && !matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}
