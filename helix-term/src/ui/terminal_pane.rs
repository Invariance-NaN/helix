use std::io::Write;
use std::sync::Arc;

use alacritty_terminal::event::{Event as AtEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::{Config as TermConfig, Term};
use alacritty_terminal::vte::ansi;
use parking_lot::Mutex;
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use tokio::task::JoinHandle;

use helix_core::Position;
use helix_view::graphics::{CursorKind, Rect};
use helix_view::input::{Event, KeyCode, KeyModifiers};
use helix_view::Editor;

use crate::compositor::{self, Component, Context, EventResult};
use tui::buffer::Buffer as Surface;

use super::terminal_view;

pub const ID: &str = "terminal-pane";


/// Event proxy that bridges alacritty_terminal events to helix.
#[derive(Clone)]
pub struct EventProxy;

impl EventListener for EventProxy {
    fn send_event(&self, event: AtEvent) {
        match event {
            AtEvent::Wakeup => {
                helix_event::request_redraw();
            }
            AtEvent::Bell => {
                // Could add bell handling later
            }
            AtEvent::Title(title) => {
                log::debug!("Terminal title changed: {}", title);
            }
            _ => {}
        }
    }
}

/// Terminal mode: Insert forwards keys to PTY, Normal allows navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMode {
    /// All keys are forwarded to the PTY.
    Insert,
    /// Vim-like navigation: scroll, copy, switch tabs, close.
    Normal,
}

/// A single terminal instance backed by a PTY and alacritty_terminal emulation.
struct TerminalInstance {
    /// alacritty_terminal::Term handles all escape sequence parsing and grid state.
    term: Arc<Mutex<Term<EventProxy>>>,
    /// The VT parser that feeds bytes into the Term.
    #[allow(dead_code)]
    parser: Arc<Mutex<ansi::Processor>>,
    /// Writer half for sending input to the PTY.
    pty_writer: Box<dyn Write + Send>,
    /// The PTY master handle for resizing.
    pty_master: Box<dyn MasterPty + Send>,
    /// Background reader task handle.
    _reader_handle: JoinHandle<()>,
    /// Title for this terminal.
    title: String,
    /// Whether the child process has exited.
    #[allow(dead_code)]
    exited: bool,
}

impl TerminalInstance {
    fn new(shell: &[String], cols: u16, rows: u16, scrollback_lines: usize) -> anyhow::Result<Self> {
        let pty_system = native_pty_system();
        let pty_pair = pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let mut cmd = CommandBuilder::new(&shell[0]);
        if shell.len() > 1 {
            cmd.args(&shell[1..]);
        }

        pty_pair.slave.spawn_command(cmd)?;
        // Drop the slave side in the parent process.
        drop(pty_pair.slave);

        let mut config = TermConfig::default();
        config.scrolling_history = scrollback_lines;
        let dimensions = terminal_view::TermDimensions::new(cols as usize, rows as usize);
        let term = Term::new(config, &dimensions, EventProxy);
        let term = Arc::new(Mutex::new(term));
        let parser = Arc::new(Mutex::new(ansi::Processor::new()));

        let mut reader = pty_pair.master.try_clone_reader()?;
        let writer = pty_pair.master.take_writer()?;

        let term_clone = Arc::clone(&term);
        let parser_clone = Arc::clone(&parser);
        let reader_handle = tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 4096];
            loop {
                match std::io::Read::read(&mut reader, &mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut term = term_clone.lock();
                        let mut parser = parser_clone.lock();
                        parser.advance(&mut *term, &buf[..n]);
                        drop(term);
                        drop(parser);
                        helix_event::request_redraw();
                    }
                    Err(e) => {
                        if e.kind() != std::io::ErrorKind::WouldBlock {
                            break;
                        }
                    }
                }
            }
        });

        Ok(TerminalInstance {
            term,
            parser,
            pty_writer: writer,
            pty_master: pty_pair.master,
            _reader_handle: reader_handle,
            title: shell[0].clone(),
            exited: false,
        })
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        let _ = self.pty_master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        let dimensions = terminal_view::TermDimensions::new(cols as usize, rows as usize);
        let mut term = self.term.lock();
        term.resize(dimensions);
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        let _ = self.pty_writer.write_all(bytes);
        let _ = self.pty_writer.flush();
    }
}

/// The compositor Component that manages terminal instances.
pub struct TerminalPane {
    terminals: Vec<TerminalInstance>,
    active: usize,
    mode: TerminalMode,
    last_area: Option<Rect>,
    shell: Vec<String>,
    height_percent: u8,
    scrollback_lines: usize,
}

impl TerminalPane {
    pub fn new(editor: &Editor) -> Self {
        let config = editor.config();
        let shell = config.shell.clone();
        let term_config = &config.integrated_terminal;
        Self {
            terminals: Vec::new(),
            active: 0,
            mode: TerminalMode::Insert,
            last_area: None,
            shell,
            height_percent: term_config.height_percent,
            scrollback_lines: term_config.scrollback_lines,
        }
    }

    /// Compute the area the terminal pane occupies (bottom portion of screen).
    fn terminal_area(&self, area: Rect) -> Rect {
        let height = (area.height as u32 * self.height_percent as u32 / 100) as u16;
        let height = height.max(3); // minimum 3 rows
        Rect::new(
            area.x,
            area.bottom().saturating_sub(height),
            area.width,
            height.min(area.height),
        )
    }

    /// The content area below the tab bar.
    fn content_area(&self, terminal_area: Rect) -> Rect {
        // 1 row for tab bar
        Rect::new(
            terminal_area.x,
            terminal_area.y + 1,
            terminal_area.width,
            terminal_area.height.saturating_sub(1),
        )
    }

    fn ensure_terminal(&mut self, area: Rect) {
        if self.terminals.is_empty() {
            let content = self.content_area(area);
            if content.width > 0 && content.height > 0 {
                match TerminalInstance::new(&self.shell, content.width, content.height, self.scrollback_lines) {
                    Ok(instance) => {
                        self.terminals.push(instance);
                        self.active = 0;
                    }
                    Err(e) => {
                        log::error!("Failed to create terminal: {}", e);
                    }
                }
            }
        }
    }

    pub fn new_terminal(&mut self) {
        if let Some(area) = self.last_area {
            let content = self.content_area(area);
            if content.width > 0 && content.height > 0 {
                match TerminalInstance::new(&self.shell, content.width, content.height, self.scrollback_lines) {
                    Ok(instance) => {
                        self.terminals.push(instance);
                        self.active = self.terminals.len() - 1;
                    }
                    Err(e) => {
                        log::error!("Failed to create terminal: {}", e);
                    }
                }
            }
        }
    }

    pub fn close_active_terminal(&mut self) {
        if !self.terminals.is_empty() {
            self.terminals.remove(self.active);
            if self.active >= self.terminals.len() && !self.terminals.is_empty() {
                self.active = self.terminals.len() - 1;
            }
        }
    }

    pub fn next_terminal(&mut self) {
        if !self.terminals.is_empty() {
            self.active = (self.active + 1) % self.terminals.len();
        }
    }

    pub fn prev_terminal(&mut self) {
        if !self.terminals.is_empty() {
            self.active = if self.active == 0 {
                self.terminals.len() - 1
            } else {
                self.active - 1
            };
        }
    }

    pub fn is_empty(&self) -> bool {
        self.terminals.is_empty()
    }

    fn render_tab_bar(&self, area: Rect, surface: &mut Surface) {
        use helix_view::graphics::{Color, Modifier};
        use helix_view::theme::Style;

        // Clear the tab bar area
        let tab_style = Style {
            fg: Some(Color::White),
            bg: Some(Color::Black),
            ..Default::default()
        };
        let active_style = Style {
            fg: Some(Color::Black),
            bg: Some(Color::White),
            add_modifier: Modifier::BOLD,
            ..Default::default()
        };

        // Fill background
        for x in area.x..area.right() {
            if let Some(cell) = surface.get_mut(x, area.y) {
                cell.set_symbol(" ");
                cell.fg = tab_style.fg.unwrap_or(Color::Reset);
                cell.bg = tab_style.bg.unwrap_or(Color::Reset);
            }
        }

        let mode_str = match self.mode {
            TerminalMode::Insert => " TERM ",
            TerminalMode::Normal => " NORM ",
        };

        // Write mode indicator
        let mode_style = if self.mode == TerminalMode::Insert {
            active_style
        } else {
            Style {
                fg: Some(Color::Black),
                bg: Some(Color::Cyan),
                add_modifier: Modifier::BOLD,
                ..Default::default()
            }
        };
        surface.set_string(
            area.x,
            area.y,
            mode_str,
            mode_style.into(),
        );

        let mut x = area.x + mode_str.len() as u16;

        for (i, terminal) in self.terminals.iter().enumerate() {
            let label = format!(" {}:{} ", i + 1, terminal.title);
            let style = if i == self.active {
                active_style
            } else {
                tab_style
            };

            if x + label.len() as u16 > area.right() {
                break;
            }

            surface.set_string(x, area.y, &label, style.into());
            x += label.len() as u16;
        }
    }

    /// Convert a helix KeyEvent to bytes suitable for a terminal PTY.
    fn key_to_bytes(key: helix_view::input::KeyEvent) -> Vec<u8> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        let mut bytes = match key.code {
            KeyCode::Char(c) => {
                if ctrl {
                    // Ctrl+letter produces control codes (0x01-0x1A)
                    let c = c.to_ascii_lowercase();
                    if c.is_ascii_lowercase() {
                        vec![c as u8 - b'a' + 1]
                    } else {
                        c.to_string().into_bytes()
                    }
                } else {
                    c.to_string().into_bytes()
                }
            }
            KeyCode::Enter => vec![b'\r'],
            KeyCode::Backspace => vec![0x7f],
            KeyCode::Tab => vec![b'\t'],
            KeyCode::Esc => vec![0x1b],
            KeyCode::Up => b"\x1b[A".to_vec(),
            KeyCode::Down => b"\x1b[B".to_vec(),
            KeyCode::Right => b"\x1b[C".to_vec(),
            KeyCode::Left => b"\x1b[D".to_vec(),
            KeyCode::Home => b"\x1b[H".to_vec(),
            KeyCode::End => b"\x1b[F".to_vec(),
            KeyCode::PageUp => b"\x1b[5~".to_vec(),
            KeyCode::PageDown => b"\x1b[6~".to_vec(),
            KeyCode::Delete => b"\x1b[3~".to_vec(),
            KeyCode::Insert => b"\x1b[2~".to_vec(),
            KeyCode::F(n) => match n {
                1 => b"\x1bOP".to_vec(),
                2 => b"\x1bOQ".to_vec(),
                3 => b"\x1bOR".to_vec(),
                4 => b"\x1bOS".to_vec(),
                5 => b"\x1b[15~".to_vec(),
                6 => b"\x1b[17~".to_vec(),
                7 => b"\x1b[18~".to_vec(),
                8 => b"\x1b[19~".to_vec(),
                9 => b"\x1b[20~".to_vec(),
                10 => b"\x1b[21~".to_vec(),
                11 => b"\x1b[23~".to_vec(),
                12 => b"\x1b[24~".to_vec(),
                _ => vec![],
            },
            _ => vec![],
        };

        // Wrap with Alt/ESC prefix for alt-modified keys
        if alt && !bytes.is_empty() && !ctrl {
            let mut alt_bytes = vec![0x1b];
            alt_bytes.extend_from_slice(&bytes);
            bytes = alt_bytes;
        }

        bytes
    }

    fn handle_key_insert(
        &mut self,
        key: helix_view::input::KeyEvent,
    ) -> EventResult {
        // Ctrl-\ switches to Normal mode
        if key.code == KeyCode::Char('\\') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.mode = TerminalMode::Normal;
            return EventResult::Consumed(None);
        }

        if let Some(terminal) = self.terminals.get_mut(self.active) {
            let bytes = Self::key_to_bytes(key);
            if !bytes.is_empty() {
                terminal.write_bytes(&bytes);
            }
        }
        EventResult::Consumed(None)
    }

    fn handle_key_normal(
        &mut self,
        key: helix_view::input::KeyEvent,
    ) -> EventResult {
        match key.code {
            // Enter insert mode
            KeyCode::Char('i') | KeyCode::Char('a') => {
                self.mode = TerminalMode::Insert;
                // Scroll to bottom when entering insert mode
                if let Some(terminal) = self.terminals.get_mut(self.active) {
                    let mut term = terminal.term.lock();
                    term.scroll_display(Scroll::Bottom);
                }
                EventResult::Consumed(None)
            }
            // Close terminal
            KeyCode::Char('q') => {
                if self.terminals.is_empty() {
                    return EventResult::Consumed(Some(Box::new(
                        |compositor: &mut compositor::Compositor, _cx| {
                            compositor.remove(ID);
                        },
                    )));
                }
                self.close_active_terminal();
                if self.terminals.is_empty() {
                    return EventResult::Consumed(Some(Box::new(
                        |compositor: &mut compositor::Compositor, _cx| {
                            compositor.remove(ID);
                        },
                    )));
                }
                EventResult::Consumed(None)
            }
            // Next/prev terminal
            KeyCode::Char('n') => {
                self.next_terminal();
                EventResult::Consumed(None)
            }
            KeyCode::Char('p') => {
                self.prev_terminal();
                EventResult::Consumed(None)
            }
            // New terminal
            KeyCode::Char('c') => {
                self.new_terminal();
                self.mode = TerminalMode::Insert;
                EventResult::Consumed(None)
            }
            // Scroll up
            KeyCode::Char('k') | KeyCode::Up => {
                if let Some(terminal) = self.terminals.get_mut(self.active) {
                    let mut term = terminal.term.lock();
                    term.scroll_display(Scroll::Delta(1));
                }
                EventResult::Consumed(None)
            }
            // Scroll down
            KeyCode::Char('j') | KeyCode::Down => {
                if let Some(terminal) = self.terminals.get_mut(self.active) {
                    let mut term = terminal.term.lock();
                    term.scroll_display(Scroll::Delta(-1));
                }
                EventResult::Consumed(None)
            }
            // Half page up
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(terminal) = self.terminals.get_mut(self.active) {
                    let mut term = terminal.term.lock();
                    let half = term.screen_lines() as i32 / 2;
                    term.scroll_display(Scroll::Delta(half));
                }
                EventResult::Consumed(None)
            }
            // Half page down
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(terminal) = self.terminals.get_mut(self.active) {
                    let mut term = terminal.term.lock();
                    let half = term.screen_lines() as i32 / 2;
                    term.scroll_display(Scroll::Delta(-half));
                }
                EventResult::Consumed(None)
            }
            // Scroll to top
            KeyCode::Char('g') => {
                if let Some(terminal) = self.terminals.get_mut(self.active) {
                    let mut term = terminal.term.lock();
                    term.scroll_display(Scroll::Top);
                }
                EventResult::Consumed(None)
            }
            // Scroll to bottom
            KeyCode::Char('G') => {
                if let Some(terminal) = self.terminals.get_mut(self.active) {
                    let mut term = terminal.term.lock();
                    term.scroll_display(Scroll::Bottom);
                }
                EventResult::Consumed(None)
            }
            // Escape: close the terminal pane (return to editor)
            KeyCode::Esc => EventResult::Consumed(Some(Box::new(
                |compositor: &mut compositor::Compositor, _cx| {
                    compositor.remove(ID);
                },
            ))),
            // Yank visible terminal content to clipboard register
            KeyCode::Char('y') => {
                if let Some(terminal) = self.terminals.get(self.active) {
                    let term = terminal.term.lock();
                    let mut text = String::new();
                    let content = term.renderable_content();
                    let mut last_line: Option<i32> = None;
                    for indexed in content.display_iter {
                        let line = indexed.point.line.0;
                        if last_line.is_some() && last_line != Some(line) {
                            text.push('\n');
                        }
                        last_line = Some(line);
                        text.push(indexed.cell.c);
                    }
                    drop(term);
                    let text_clone = text;
                    return EventResult::Consumed(Some(Box::new(
                        move |_compositor, cx: &mut compositor::Context| {
                            if let Err(e) = cx.editor.registers.write('+', vec![text_clone]) {
                                cx.editor.set_error(format!("Failed to yank: {}", e));
                            }
                        },
                    )));
                }
                EventResult::Consumed(None)
            }
            // Paste from clipboard register into terminal
            KeyCode::Char('P') => {
                return EventResult::Consumed(Some(Box::new(
                    |compositor: &mut compositor::Compositor, cx: &mut compositor::Context| {
                        let content = cx
                            .editor
                            .registers
                            .read('+', &cx.editor)
                            .and_then(|mut vals| vals.next().map(|v| v.to_string()));
                        if let Some(pane) = compositor.find_id::<TerminalPane>(ID) {
                            if let Some(content) = content {
                                if let Some(terminal) = pane.terminals.get_mut(pane.active) {
                                    terminal.write_bytes(content.as_bytes());
                                }
                            }
                        }
                    },
                )));
            }
            _ => EventResult::Consumed(None),
        }
    }

    fn handle_paste(&mut self, contents: &str) -> EventResult {
        if self.mode == TerminalMode::Insert {
            if let Some(terminal) = self.terminals.get_mut(self.active) {
                // Use bracketed paste mode
                terminal.write_bytes(b"\x1b[200~");
                terminal.write_bytes(contents.as_bytes());
                terminal.write_bytes(b"\x1b[201~");
            }
        }
        EventResult::Consumed(None)
    }
}

impl Component for TerminalPane {
    fn handle_event(&mut self, event: &Event, _ctx: &mut Context) -> EventResult {
        match event {
            Event::Key(key) => match self.mode {
                TerminalMode::Insert => self.handle_key_insert(*key),
                TerminalMode::Normal => self.handle_key_normal(*key),
            },
            Event::Paste(contents) => self.handle_paste(contents),
            Event::Resize(_, _) => {
                // Force resize on next render
                self.last_area = None;
                EventResult::Consumed(None)
            }
            _ => EventResult::Ignored(None),
        }
    }

    fn render(&mut self, area: Rect, surface: &mut Surface, _ctx: &mut Context) {
        let terminal_area = self.terminal_area(area);

        // Ensure we have at least one terminal
        self.ensure_terminal(terminal_area);

        // Render the tab bar
        self.render_tab_bar(
            Rect::new(terminal_area.x, terminal_area.y, terminal_area.width, 1),
            surface,
        );

        let content_area = self.content_area(terminal_area);

        // Resize if area changed
        if self.last_area != Some(terminal_area) {
            if content_area.width > 0 && content_area.height > 0 {
                for terminal in &mut self.terminals {
                    terminal.resize(content_area.width, content_area.height);
                }
            }
            self.last_area = Some(terminal_area);
        }

        // Render the active terminal
        if let Some(terminal) = self.terminals.get(self.active) {
            let term = terminal.term.lock();
            terminal_view::render_terminal(&term, content_area, surface);
        }
    }

    fn cursor(&self, area: Rect, _ctx: &Editor) -> (Option<Position>, CursorKind) {
        if self.mode != TerminalMode::Insert {
            return (None, CursorKind::Hidden);
        }

        if let Some(terminal) = self.terminals.get(self.active) {
            let terminal_area = self.terminal_area(area);
            let content_area = self.content_area(terminal_area);
            let term = terminal.term.lock();
            if let Some((x, y)) = terminal_view::get_cursor_position(&term, content_area) {
                return (
                    Some(Position::new(y as usize, x as usize)),
                    CursorKind::Block,
                );
            }
        }
        (None, CursorKind::Hidden)
    }

    fn id(&self) -> Option<&'static str> {
        Some(ID)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helix_view::input::KeyEvent;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn key_ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::CONTROL,
        }
    }

    fn key_alt(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::ALT,
        }
    }

    #[test]
    fn test_key_to_bytes_chars() {
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Char('a'))), b"a");
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Char('Z'))), b"Z");
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Char('1'))), b"1");
    }

    #[test]
    fn test_key_to_bytes_control() {
        // Ctrl+A = 0x01
        assert_eq!(
            TerminalPane::key_to_bytes(key_ctrl(KeyCode::Char('a'))),
            vec![0x01]
        );
        // Ctrl+C = 0x03
        assert_eq!(
            TerminalPane::key_to_bytes(key_ctrl(KeyCode::Char('c'))),
            vec![0x03]
        );
        // Ctrl+Z = 0x1A
        assert_eq!(
            TerminalPane::key_to_bytes(key_ctrl(KeyCode::Char('z'))),
            vec![0x1a]
        );
    }

    #[test]
    fn test_key_to_bytes_special() {
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Enter)), vec![b'\r']);
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Backspace)), vec![0x7f]);
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Tab)), vec![b'\t']);
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Esc)), vec![0x1b]);
    }

    #[test]
    fn test_key_to_bytes_arrows() {
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Up)), b"\x1b[A".to_vec());
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Down)), b"\x1b[B".to_vec());
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Right)), b"\x1b[C".to_vec());
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Left)), b"\x1b[D".to_vec());
    }

    #[test]
    fn test_key_to_bytes_function_keys() {
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::F(1))), b"\x1bOP".to_vec());
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::F(5))), b"\x1b[15~".to_vec());
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::F(12))), b"\x1b[24~".to_vec());
    }

    #[test]
    fn test_key_to_bytes_alt() {
        // Alt+a = ESC + 'a'
        assert_eq!(
            TerminalPane::key_to_bytes(key_alt(KeyCode::Char('a'))),
            vec![0x1b, b'a']
        );
    }

    #[test]
    fn test_key_to_bytes_navigation() {
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Home)), b"\x1b[H".to_vec());
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::End)), b"\x1b[F".to_vec());
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::PageUp)), b"\x1b[5~".to_vec());
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::PageDown)), b"\x1b[6~".to_vec());
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Delete)), b"\x1b[3~".to_vec());
        assert_eq!(TerminalPane::key_to_bytes(key(KeyCode::Insert)), b"\x1b[2~".to_vec());
    }
}
