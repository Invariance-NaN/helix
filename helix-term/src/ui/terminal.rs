//! Minimal integrated terminal for Helix.
//!
//! This is a best-effort v0: a single full-screen terminal overlay, backed
//! by `alacritty_terminal` for VT parsing + PTY management and rendered into
//! the helix-tui `Surface`. It is not wired into the split layout, and many
//! niceties (mouse, OSC-52 clipboard bridging, IME, bracketed paste toggles,
//! per-terminal themes, scrollback UI) are intentionally out of scope.
//!
//! Open with `:terminal` (alias `:term`). While focused, all keys are routed
//! to the child shell, except `Ctrl-Shift-Q` which closes the view and
//! `Ctrl-Shift-N` which spawns an additional terminal (multi-terminal
//! support is a simple vector; switching is via `:terminal-next` /
//! `:terminal-prev`).

use alacritty_terminal::event::{Event as TermEvent, EventListener, Notify, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, Msg, Notifier};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{test::TermSize, Config as TermConfig, Term};
use alacritty_terminal::tty::{self, Options as PtyOptions};
use alacritty_terminal::vte::ansi::{Color as VtColor, NamedColor};

use std::borrow::Cow;
use std::sync::Arc;

use helix_view::graphics::{Color, CursorKind, Rect, Style};
use helix_view::input::{Event, KeyEvent};
use helix_view::keyboard::{KeyCode, KeyModifiers};

use crate::compositor::{Component, Context, EventResult};
use tui::buffer::Buffer as Surface;

/// Listener proxy that triggers a compositor redraw whenever the terminal
/// emits any event (reads, title changes, bell, child exit, ...).
#[derive(Clone)]
pub struct RedrawProxy {
    #[doc(hidden)]
    pub exited: Arc<std::sync::atomic::AtomicBool>,
}

impl EventListener for RedrawProxy {
    fn send_event(&self, event: TermEvent) {
        if matches!(event, TermEvent::Exit | TermEvent::ChildExit(_)) {
            self.exited.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        helix_event::request_redraw();
    }
}

/// A single PTY-backed terminal session.
pub struct TerminalSession {
    term: Arc<FairMutex<Term<RedrawProxy>>>,
    notifier: Notifier,
    exited: Arc<std::sync::atomic::AtomicBool>,
    size: (u16, u16), // (cols, rows)
    _io_handle: Option<std::thread::JoinHandle<(
        EventLoop<alacritty_terminal::tty::Pty, RedrawProxy>,
        alacritty_terminal::event_loop::State,
    )>>,
}

impl TerminalSession {
    pub fn spawn(cols: u16, rows: u16) -> anyhow::Result<Self> {
        Self::spawn_with(PtyOptions::default(), cols, rows)
    }

    pub fn spawn_with(opts: PtyOptions, cols: u16, rows: u16) -> anyhow::Result<Self> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let window_size = WindowSize {
            num_cols: cols,
            num_lines: rows,
            cell_width: 1,
            cell_height: 1,
        };
        let size = TermSize::new(cols as usize, rows as usize);

        let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let proxy = RedrawProxy {
            exited: exited.clone(),
        };

        let term = Term::new(TermConfig::default(), &size, proxy.clone());
        let term = Arc::new(FairMutex::new(term));

        let pty = tty::new(&opts, window_size, 0)
            .map_err(|e| anyhow::anyhow!("failed to open pty: {e}"))?;

        let event_loop = EventLoop::new(term.clone(), proxy, pty, false, false)
            .map_err(|e| anyhow::anyhow!("failed to start pty event loop: {e}"))?;
        let notifier = Notifier(event_loop.channel());
        let handle = event_loop.spawn();

        Ok(Self {
            term,
            notifier,
            exited,
            size: (cols, rows),
            _io_handle: Some(handle),
        })
    }

    pub fn exited(&self) -> bool {
        self.exited.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    /// Send raw bytes to the PTY (e.g. typed characters, escape sequences).
    pub fn write<B: Into<Cow<'static, [u8]>>>(&self, bytes: B) {
        self.notifier.notify(bytes);
    }

    /// Resize the terminal to the given grid dimensions.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(1);
        let rows = rows.max(1);
        if (cols, rows) == self.size {
            return;
        }
        let size = TermSize::new(cols as usize, rows as usize);
        self.term.lock().resize(size);
        let _ = self.notifier.0.send(Msg::Resize(WindowSize {
            num_cols: cols,
            num_lines: rows,
            cell_width: 1,
            cell_height: 1,
        }));
        self.size = (cols, rows);
    }

    /// Run `f` with a lock on the underlying terminal. Used by rendering
    /// and tests.
    pub fn with_term<R>(&self, f: impl FnOnce(&Term<RedrawProxy>) -> R) -> R {
        let guard = self.term.lock();
        f(&guard)
    }

    /// Extract the current visible screen as a plain string (no styling).
    /// Primarily for testing.
    pub fn visible_text(&self) -> String {
        self.with_term(|term| {
            let cols = term.columns();
            let lines = term.screen_lines();
            let mut out = String::with_capacity(cols * lines + lines);
            for line in 0..lines {
                for col in 0..cols {
                    let point = alacritty_terminal::index::Point::new(
                        alacritty_terminal::index::Line(line as i32),
                        alacritty_terminal::index::Column(col),
                    );
                    out.push(term.grid()[point].c);
                }
                out.push('\n');
            }
            out
        })
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = self.notifier.0.send(Msg::Shutdown);
    }
}

fn convert_color(c: VtColor) -> Option<Color> {
    match c {
        VtColor::Named(n) => match n {
            NamedColor::Black | NamedColor::DimBlack => Some(Color::Black),
            NamedColor::Red | NamedColor::DimRed => Some(Color::Red),
            NamedColor::Green | NamedColor::DimGreen => Some(Color::Green),
            NamedColor::Yellow | NamedColor::DimYellow => Some(Color::Yellow),
            NamedColor::Blue | NamedColor::DimBlue => Some(Color::Blue),
            NamedColor::Magenta | NamedColor::DimMagenta => Some(Color::Magenta),
            NamedColor::Cyan | NamedColor::DimCyan => Some(Color::Cyan),
            NamedColor::White | NamedColor::DimWhite => Some(Color::Gray),
            NamedColor::BrightBlack => Some(Color::LightGray),
            NamedColor::BrightRed => Some(Color::LightRed),
            NamedColor::BrightGreen => Some(Color::LightGreen),
            NamedColor::BrightYellow => Some(Color::LightYellow),
            NamedColor::BrightBlue => Some(Color::LightBlue),
            NamedColor::BrightMagenta => Some(Color::LightMagenta),
            NamedColor::BrightCyan => Some(Color::LightCyan),
            NamedColor::BrightWhite => Some(Color::White),
            NamedColor::Foreground | NamedColor::BrightForeground | NamedColor::DimForeground => {
                None
            }
            NamedColor::Background => None,
            NamedColor::Cursor => None,
        },
        VtColor::Spec(rgb) => Some(Color::Rgb(rgb.r, rgb.g, rgb.b)),
        VtColor::Indexed(i) => Some(Color::Indexed(i)),
    }
}

/// Translate a helix `KeyEvent` to the byte sequence a terminal expects.
/// Intentionally conservative — covers printables, control chars, arrows,
/// function keys 1-12, home/end/ins/del/pageup/pagedown, enter, tab,
/// backspace, and escape.
pub fn encode_key(key: KeyEvent) -> Option<Cow<'static, [u8]>> {
    use KeyCode::*;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    let esc_prefix = |bytes: Vec<u8>| -> Cow<'static, [u8]> {
        if alt {
            let mut v = Vec::with_capacity(bytes.len() + 1);
            v.push(0x1b);
            v.extend_from_slice(&bytes);
            Cow::Owned(v)
        } else {
            Cow::Owned(bytes)
        }
    };

    Some(match key.code {
        Char(c) => {
            if ctrl {
                let cc = c.to_ascii_lowercase();
                let byte = match cc {
                    '@' | ' ' => 0u8,
                    'a'..='z' => (cc as u8) - b'a' + 1,
                    '[' => 0x1b,
                    '\\' => 0x1c,
                    ']' => 0x1d,
                    '^' => 0x1e,
                    '_' | '?' => 0x1f,
                    _ => return None,
                };
                esc_prefix(vec![byte])
            } else {
                let mut buf = [0u8; 4];
                let s = c.encode_utf8(&mut buf);
                esc_prefix(s.as_bytes().to_vec())
            }
        }
        Enter => esc_prefix(b"\r".to_vec()),
        Tab => esc_prefix(b"\t".to_vec()),
        Backspace => esc_prefix(b"\x7f".to_vec()),
        Esc => esc_prefix(b"\x1b".to_vec()),
        Left => esc_prefix(b"\x1b[D".to_vec()),
        Right => esc_prefix(b"\x1b[C".to_vec()),
        Up => esc_prefix(b"\x1b[A".to_vec()),
        Down => esc_prefix(b"\x1b[B".to_vec()),
        Home => esc_prefix(b"\x1b[H".to_vec()),
        End => esc_prefix(b"\x1b[F".to_vec()),
        PageUp => esc_prefix(b"\x1b[5~".to_vec()),
        PageDown => esc_prefix(b"\x1b[6~".to_vec()),
        Insert => esc_prefix(b"\x1b[2~".to_vec()),
        Delete => esc_prefix(b"\x1b[3~".to_vec()),
        F(n) => {
            let seq: &[u8] = match n {
                1 => b"\x1bOP",
                2 => b"\x1bOQ",
                3 => b"\x1bOR",
                4 => b"\x1bOS",
                5 => b"\x1b[15~",
                6 => b"\x1b[17~",
                7 => b"\x1b[18~",
                8 => b"\x1b[19~",
                9 => b"\x1b[20~",
                10 => b"\x1b[21~",
                11 => b"\x1b[23~",
                12 => b"\x1b[24~",
                _ => return None,
            };
            esc_prefix(seq.to_vec())
        }
        _ => return None,
    })
}

/// The actual compositor component.
pub struct TerminalView {
    sessions: Vec<TerminalSession>,
    active: usize,
}

impl TerminalView {
    pub const ID: &'static str = "terminal";

    pub fn new(session: TerminalSession) -> Self {
        Self {
            sessions: vec![session],
            active: 0,
        }
    }

    pub fn push_session(&mut self, session: TerminalSession) {
        self.sessions.push(session);
        self.active = self.sessions.len() - 1;
    }

    pub fn next_session(&mut self) {
        if !self.sessions.is_empty() {
            self.active = (self.active + 1) % self.sessions.len();
        }
    }

    pub fn prev_session(&mut self) {
        if !self.sessions.is_empty() {
            self.active = (self.active + self.sessions.len() - 1) % self.sessions.len();
        }
    }

    pub fn active(&self) -> &TerminalSession {
        &self.sessions[self.active]
    }

    pub fn active_mut(&mut self) -> &mut TerminalSession {
        &mut self.sessions[self.active]
    }
}

impl Component for TerminalView {
    fn id(&self) -> Option<&'static str> {
        Some(Self::ID)
    }

    fn handle_event(&mut self, event: &Event, _ctx: &mut Context) -> EventResult {
        match event {
            Event::Key(key) => {
                // Close on Ctrl-Shift-Q — chosen to avoid colliding with
                // common shell and editor shortcuts.
                if key.code == KeyCode::Char('q')
                    && key
                        .modifiers
                        .contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT)
                {
                    return EventResult::Consumed(Some(Box::new(|compositor, _| {
                        compositor.remove(TerminalView::ID);
                    })));
                }
                // Cycle terminals on Ctrl-Shift-N.
                if key.code == KeyCode::Char('n')
                    && key
                        .modifiers
                        .contains(KeyModifiers::CONTROL | KeyModifiers::SHIFT)
                {
                    self.next_session();
                    return EventResult::Consumed(None);
                }
                if let Some(bytes) = encode_key(*key) {
                    self.active().write(bytes);
                }
                EventResult::Consumed(None)
            }
            Event::Resize(_, _) => EventResult::Ignored(None),
            Event::Paste(text) => {
                self.active().write(text.clone().into_bytes());
                EventResult::Consumed(None)
            }
            _ => EventResult::Ignored(None),
        }
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, _ctx: &mut Context) {
        // Keep the PTY size in sync with the render area.
        let cols = area.width;
        let rows = area.height.saturating_sub(1); // reserve 1 row for status
        self.active_mut().resize(cols, rows);

        let session = &self.sessions[self.active];
        let origin_x = area.x;
        let origin_y = area.y;
        session.with_term(|term| {
            let grid = term.grid();
            let display_offset = grid.display_offset();
            let screen_lines = term.screen_lines();
            let columns = term.columns();
            for line in 0..screen_lines {
                for col in 0..columns {
                    let point = alacritty_terminal::index::Point::new(
                        alacritty_terminal::index::Line(line as i32 - display_offset as i32),
                        alacritty_terminal::index::Column(col),
                    );
                    let cell = &grid[point];
                    let mut buf = [0u8; 4];
                    let ch = if cell.c == '\0' { ' ' } else { cell.c };
                    let s = ch.encode_utf8(&mut buf);
                    let x = origin_x + col as u16;
                    let y = origin_y + line as u16;
                    if x >= origin_x + area.width || y >= origin_y + area.height {
                        continue;
                    }
                    let target = &mut surface[(x, y)];
                    target.set_symbol(s);
                    let mut style = Style::default();
                    if let Some(fg) = convert_color(cell.fg) {
                        style = style.fg(fg);
                    }
                    if let Some(bg) = convert_color(cell.bg) {
                        style = style.bg(bg);
                    }
                    if cell.flags.contains(Flags::BOLD) {
                        style = style.add_modifier(helix_view::graphics::Modifier::BOLD);
                    }
                    if cell.flags.contains(Flags::ITALIC) {
                        style = style.add_modifier(helix_view::graphics::Modifier::ITALIC);
                    }
                    if cell.flags.contains(Flags::INVERSE) {
                        style = style.add_modifier(helix_view::graphics::Modifier::REVERSED);
                    }
                    target.set_style(style);
                }
            }
        });

        // Footer / status row.
        let footer = format!(
            " terminal [{}/{}]  Ctrl-Shift-Q: close   Ctrl-Shift-N: next ",
            self.active + 1,
            self.sessions.len()
        );
        let y = origin_y + area.height.saturating_sub(1);
        surface.set_stringn(
            origin_x,
            y,
            footer,
            area.width as usize,
            Style::default().add_modifier(helix_view::graphics::Modifier::REVERSED),
        );
    }

    fn cursor(&self, area: Rect, _ctx: &helix_view::Editor) -> (Option<Position>, CursorKind) {
        let session = &self.sessions[self.active];
        let (cx, cy) = session.with_term(|term| {
            let p = term.grid().cursor.point;
            (p.column.0 as u16, p.line.0.max(0) as u16)
        });
        let pos = Position::new((area.y + cy) as usize, (area.x + cx) as usize);
        (Some(pos), CursorKind::Block)
    }

    fn required_size(&mut self, viewport: (u16, u16)) -> Option<(u16, u16)> {
        Some(viewport)
    }
}

use helix_core::Position;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_printable_ascii() {
        let key = KeyEvent {
            code: KeyCode::Char('x'),
            modifiers: KeyModifiers::empty(),
        };
        assert_eq!(&*encode_key(key).unwrap(), b"x");
    }

    #[test]
    fn encode_ctrl_c() {
        let key = KeyEvent {
            code: KeyCode::Char('c'),
            modifiers: KeyModifiers::CONTROL,
        };
        assert_eq!(&*encode_key(key).unwrap(), &[0x03]);
    }

    #[test]
    fn encode_alt_char_prepends_esc() {
        let key = KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::ALT,
        };
        assert_eq!(&*encode_key(key).unwrap(), &[0x1b, b'a']);
    }

    #[test]
    fn encode_arrow_keys() {
        for (code, expected) in [
            (KeyCode::Up, b"\x1b[A".as_ref()),
            (KeyCode::Down, b"\x1b[B".as_ref()),
            (KeyCode::Right, b"\x1b[C".as_ref()),
            (KeyCode::Left, b"\x1b[D".as_ref()),
        ] {
            let k = KeyEvent {
                code,
                modifiers: KeyModifiers::empty(),
            };
            assert_eq!(&*encode_key(k).unwrap(), expected);
        }
    }

    // Integration-ish test: spawn a shell, run `echo helix-terminal-ok`,
    // and verify the output shows up on the visible grid.
    #[test]
    fn session_runs_shell_and_captures_output() {
        // Skip on systems without /bin/sh (should be none, but be safe).
        if !std::path::Path::new("/bin/sh").exists() {
            return;
        }
        let opts = PtyOptions {
            shell: Some(alacritty_terminal::tty::Shell::new(
                "/bin/sh".to_string(),
                vec!["-c".to_string(), "printf helix-terminal-ok; sleep 0.2".to_string()],
            )),
            ..PtyOptions::default()
        };
        let session = TerminalSession::spawn_with(opts, 80, 24).expect("spawn");
        // Wait up to ~3s for output.
        for _ in 0..60 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if session.visible_text().contains("helix-terminal-ok") {
                return;
            }
        }
        panic!(
            "expected output not found. visible:\n{}",
            session.visible_text()
        );
    }
}
