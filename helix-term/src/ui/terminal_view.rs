use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::cell::Flags as CellFlags;
use alacritty_terminal::term::Term;
use alacritty_terminal::vte::ansi::{Color as AtColor, NamedColor};
use helix_view::graphics::{Color, Modifier, Rect, UnderlineStyle};
use tui::buffer::Buffer as Surface;

use alacritty_terminal::event::EventListener;

/// Convert an alacritty terminal color to a helix Color.
pub fn alacritty_color_to_helix(color: AtColor) -> Color {
    match color {
        AtColor::Named(named) => match named {
            NamedColor::Black | NamedColor::DimBlack => Color::Black,
            NamedColor::Red | NamedColor::DimRed => Color::Red,
            NamedColor::Green | NamedColor::DimGreen => Color::Green,
            NamedColor::Yellow | NamedColor::DimYellow => Color::Yellow,
            NamedColor::Blue | NamedColor::DimBlue => Color::Blue,
            NamedColor::Magenta | NamedColor::DimMagenta => Color::Magenta,
            NamedColor::Cyan | NamedColor::DimCyan => Color::Cyan,
            NamedColor::White | NamedColor::DimWhite => Color::Gray,
            NamedColor::BrightBlack => Color::LightGray,
            NamedColor::BrightRed => Color::LightRed,
            NamedColor::BrightGreen => Color::LightGreen,
            NamedColor::BrightYellow => Color::LightYellow,
            NamedColor::BrightBlue => Color::LightBlue,
            NamedColor::BrightMagenta => Color::LightMagenta,
            NamedColor::BrightCyan => Color::LightCyan,
            NamedColor::BrightWhite => Color::White,
            NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => {
                Color::Reset
            }
            NamedColor::Background => Color::Reset,
            NamedColor::Cursor => Color::Reset,
        },
        AtColor::Spec(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
        AtColor::Indexed(idx) => Color::Indexed(idx),
    }
}

/// Convert alacritty cell flags to helix Modifier bitflags.
pub fn cell_flags_to_modifier(flags: CellFlags) -> Modifier {
    let mut modifier = Modifier::empty();
    if flags.contains(CellFlags::BOLD) {
        modifier |= Modifier::BOLD;
    }
    if flags.contains(CellFlags::ITALIC) {
        modifier |= Modifier::ITALIC;
    }
    if flags.contains(CellFlags::DIM) {
        modifier |= Modifier::DIM;
    }
    if flags.contains(CellFlags::HIDDEN) {
        modifier |= Modifier::HIDDEN;
    }
    if flags.contains(CellFlags::STRIKEOUT) {
        modifier |= Modifier::CROSSED_OUT;
    }
    modifier
}

/// Convert alacritty cell flags to helix UnderlineStyle.
pub fn cell_flags_to_underline(flags: CellFlags) -> UnderlineStyle {
    if flags.contains(CellFlags::UNDERCURL) {
        UnderlineStyle::Curl
    } else if flags.contains(CellFlags::DOUBLE_UNDERLINE) {
        UnderlineStyle::DoubleLine
    } else if flags.contains(CellFlags::DOTTED_UNDERLINE) {
        UnderlineStyle::Dotted
    } else if flags.contains(CellFlags::DASHED_UNDERLINE) {
        UnderlineStyle::Dashed
    } else if flags.contains(CellFlags::UNDERLINE) {
        UnderlineStyle::Line
    } else {
        UnderlineStyle::Reset
    }
}

/// Render the contents of an alacritty Term onto a helix-tui Surface.
pub fn render_terminal<T: EventListener>(
    term: &Term<T>,
    area: Rect,
    surface: &mut Surface,
) {
    let content = term.renderable_content();

    for indexed in content.display_iter {
        let point = indexed.point;

        // Point.line is 0-based from top of visible area
        let y = area.y + point.line.0 as u16;
        let x = area.x + point.column.0 as u16;

        if x >= area.right() || y >= area.bottom() {
            continue;
        }

        let cell = &indexed.cell;

        // Skip wide char spacers
        if cell.flags.contains(CellFlags::WIDE_CHAR_SPACER)
            || cell.flags.contains(CellFlags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }

        if let Some(surface_cell) = surface.get_mut(x, y) {
            let mut fg = alacritty_color_to_helix(cell.fg);
            let mut bg = alacritty_color_to_helix(cell.bg);

            // Handle INVERSE flag
            if cell.flags.contains(CellFlags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }

            surface_cell.set_symbol(&cell.c.to_string());
            surface_cell.fg = fg;
            surface_cell.bg = bg;
            surface_cell.modifier = cell_flags_to_modifier(cell.flags);
            surface_cell.underline_style = cell_flags_to_underline(cell.flags);
            if let Some(underline_color) = cell.underline_color() {
                surface_cell.underline_color = alacritty_color_to_helix(underline_color);
            }
        }
    }
}

/// Get the terminal cursor position relative to the given area.
pub fn get_cursor_position<T: EventListener>(
    term: &Term<T>,
    area: Rect,
) -> Option<(u16, u16)> {
    let content = term.renderable_content();
    let cursor = content.cursor;

    let x = area.x + cursor.point.column.0 as u16;
    let y = area.y + cursor.point.line.0 as u16;

    if x < area.right() && y < area.bottom() {
        Some((x, y))
    } else {
        None
    }
}

/// A dimensions type for creating/resizing a Term.
pub struct TermDimensions {
    pub columns: usize,
    pub screen_lines: usize,
}

impl TermDimensions {
    pub fn new(columns: usize, screen_lines: usize) -> Self {
        Self {
            columns,
            screen_lines,
        }
    }
}

impl Dimensions for TermDimensions {
    fn total_lines(&self) -> usize {
        self.screen_lines
    }

    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    fn columns(&self) -> usize {
        self.columns
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::vte::ansi::Rgb;

    #[test]
    fn test_named_color_mapping() {
        assert_eq!(alacritty_color_to_helix(AtColor::Named(NamedColor::Black)), Color::Black);
        assert_eq!(alacritty_color_to_helix(AtColor::Named(NamedColor::Red)), Color::Red);
        assert_eq!(alacritty_color_to_helix(AtColor::Named(NamedColor::Green)), Color::Green);
        assert_eq!(alacritty_color_to_helix(AtColor::Named(NamedColor::Yellow)), Color::Yellow);
        assert_eq!(alacritty_color_to_helix(AtColor::Named(NamedColor::Blue)), Color::Blue);
        assert_eq!(alacritty_color_to_helix(AtColor::Named(NamedColor::Magenta)), Color::Magenta);
        assert_eq!(alacritty_color_to_helix(AtColor::Named(NamedColor::Cyan)), Color::Cyan);
        assert_eq!(alacritty_color_to_helix(AtColor::Named(NamedColor::White)), Color::Gray);
        assert_eq!(
            alacritty_color_to_helix(AtColor::Named(NamedColor::BrightRed)),
            Color::LightRed
        );
        assert_eq!(
            alacritty_color_to_helix(AtColor::Named(NamedColor::BrightWhite)),
            Color::White
        );
        assert_eq!(
            alacritty_color_to_helix(AtColor::Named(NamedColor::Foreground)),
            Color::Reset
        );
    }

    #[test]
    fn test_spec_color_mapping() {
        let rgb = Rgb { r: 128, g: 64, b: 255 };
        assert_eq!(alacritty_color_to_helix(AtColor::Spec(rgb)), Color::Rgb(128, 64, 255));
    }

    #[test]
    fn test_indexed_color_mapping() {
        assert_eq!(alacritty_color_to_helix(AtColor::Indexed(42)), Color::Indexed(42));
        assert_eq!(alacritty_color_to_helix(AtColor::Indexed(0)), Color::Indexed(0));
        assert_eq!(alacritty_color_to_helix(AtColor::Indexed(255)), Color::Indexed(255));
    }

    #[test]
    fn test_cell_flags_to_modifier() {
        assert_eq!(cell_flags_to_modifier(CellFlags::empty()), Modifier::empty());
        assert_eq!(cell_flags_to_modifier(CellFlags::BOLD), Modifier::BOLD);
        assert_eq!(cell_flags_to_modifier(CellFlags::ITALIC), Modifier::ITALIC);
        assert_eq!(cell_flags_to_modifier(CellFlags::DIM), Modifier::DIM);
        assert_eq!(cell_flags_to_modifier(CellFlags::HIDDEN), Modifier::HIDDEN);
        assert_eq!(cell_flags_to_modifier(CellFlags::STRIKEOUT), Modifier::CROSSED_OUT);
        assert_eq!(
            cell_flags_to_modifier(CellFlags::BOLD | CellFlags::ITALIC),
            Modifier::BOLD | Modifier::ITALIC
        );
    }

    #[test]
    fn test_cell_flags_to_underline() {
        assert_eq!(cell_flags_to_underline(CellFlags::empty()), UnderlineStyle::Reset);
        assert_eq!(cell_flags_to_underline(CellFlags::UNDERLINE), UnderlineStyle::Line);
        assert_eq!(cell_flags_to_underline(CellFlags::UNDERCURL), UnderlineStyle::Curl);
        assert_eq!(
            cell_flags_to_underline(CellFlags::DOUBLE_UNDERLINE),
            UnderlineStyle::DoubleLine
        );
        assert_eq!(
            cell_flags_to_underline(CellFlags::DOTTED_UNDERLINE),
            UnderlineStyle::Dotted
        );
        assert_eq!(
            cell_flags_to_underline(CellFlags::DASHED_UNDERLINE),
            UnderlineStyle::Dashed
        );
    }
}
