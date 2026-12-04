use std::{
  io,
  ops::{Deref, DerefMut},
  path::{Path, PathBuf},
  sync::Arc,
  time::{Duration, Instant},
};

use anstyle_parse::Parser;

pub use crate::{
  emulator::{Emulator, MouseMode},
  grid::Line,
  keys::{Arrow, InputModes},
  mouse::MouseModes,
  pagelist::LineRef,
  pty::{Pty, SpawnSpec},
  screen::{Lines, Screen},
};
use crate::{
  pagelist::{PageList, PinId},
  session::{Core, ReaderThread, Shared, Writer},
};

mod control;
mod emulator;
mod grid;
pub mod keys;
pub mod mouse;
mod pagelist;
mod pty;
mod screen;
mod session;

#[cfg(test)]
mod tests;

#[cfg(test)]
#[macro_use]
extern crate expect_test;

#[macro_use]
extern crate log;

#[macro_use]
extern crate be_macros;

/// The most lines kept in scrollback. Older lines are dropped.
const SCROLLBACK_LIMIT: usize = 10_000;

/// How many bytes to read from the pty at once.
const READ_SIZE: usize = 64 * 1024;

/// The longest `Terminal::update` spends parsing before it gives the caller a
/// turn. Output that is still queued is picked up by the next call (see
/// `has_pending_output`), so that a program that prints a lot can't freeze the
/// ui.
const UPDATE_BUDGET: Duration = Duration::from_millis(3);

/// How long output is held back after a program starts a synchronized update
/// (mode 2026) without finishing it. Programs that crash mid-update shouldn't
/// freeze the screen.
pub(crate) const SYNC_TIMEOUT: Duration = Duration::from_millis(150);

/// The most output held back for a synchronized update, before it is shown
/// anyway.
pub(crate) const SYNC_MAX_HELD: usize = 4 * 1024 * 1024;

/// The sequence that ends a synchronized update.
pub(crate) const SYNC_END: &[u8] = b"\x1b[?2026l";

/// A source of terminal bytes, and a sink for input. This is the process (or
/// remote process) on the other side of the terminal.
pub trait PtyHost {
  /// Reads available output without blocking. Returns `WouldBlock` when there
  /// is nothing to read. A closed pty is reported as `Ok(0)` or an `EIO` error.
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>;

  /// Queues bytes to be sent to the pty. They are sent on `flush`.
  fn write_bytes(&mut self, bytes: &[u8]);
  fn has_pending_writes(&self) -> bool;
  /// Sends as many queued bytes as possible, without blocking.
  fn flush(&mut self);

  fn resize(&mut self, size: Size);
  fn current_dir(&self) -> PathBuf;

  /// Sets a function to call (from any thread) when output may be available.
  /// Implementations should not call it more often than needed, and must stop
  /// calling it when dropped.
  fn set_wake(&mut self, wake: Box<dyn Fn() + Send>);

  /// The exit status of the process, if it has exited. Does not block. Signals
  /// are reported as `128 + signal`. Hosts without a process report `None`.
  fn exit_status(&mut self) -> Option<i32> { None }

  /// Sends a signal to the process (group). Does nothing by default.
  fn signal(&mut self, _sig: i32) {}
}

pub struct Terminal {
  shared:  Arc<Shared>,
  backend: Backend,

  // The colors last given to `set_default_colors`, so that the reader is only
  // told when they change.
  colors: Option<([u8; 3], [u8; 3])>,
}

/// What reads the pty. Either way, the output goes through a `Core`, which
/// parses it and publishes the screen. See `session`.
enum Backend {
  /// A thread reads the pty as soon as there is output, whether or not
  /// anything is being drawn.
  Threaded {
    // Stops the thread when dropped, so it is first.
    reader: ReaderThread,
    writer: Arc<Writer>,
    // Still here for finding the shell's directory.
    pty:    Pty,
  },
  /// The host can't leave the thread it was made on (a remote terminal is
  /// read from the connection, which is driven by the ui's thread), so `update`
  /// reads it.
  Pumped {
    host:           Box<dyn PtyHost>,
    core:           Core,
    read_buf:       Box<[u8]>,
    pending_output: bool,
  },
}

/// How the cursor is drawn, set by the program with `CSI Ps SP q`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorShape {
  #[default]
  Block,
  Underline,
  Bar,
}

#[derive(Clone, Copy)]
pub struct Cursor {
  pub pos:            Position,
  pub visible:        bool,
  pub insert:         bool,
  pub line_feed:      bool,
  pub blink:          bool,
  pub shape:          CursorShape,
  pub auto_wrap:      bool,
  pub pending_wrap:   bool,
  pub style:          Style,
  pub active_charset: usize,
}

pub struct TerminalState {
  // The screen that is shown, and everything above it in scrollback. The
  // alternate screen has no scrollback of its own.
  pages:        PageList,
  // Holds the cursor over a resize, so that it stays on the same text when the
  // lines are reflowed. The cursor itself is `cursor.pos`, which is only
  // copied to and from the pin around a resize.
  cursor_pin:   PinId,
  pub cursor:   Cursor,
  saved_cursor: Option<Cursor>,
  size:         Size,

  // The line at the top of the view, when it is scrolled back. `None` follows
  // the bottom. This is a pin in the primary screen, so the view stays on the
  // same text as lines are pushed into scrollback or the screen is resized.
  viewport: Option<PinId>,

  // Bumped before each batch of changes, so that renderers can tell which lines
  // changed. See `LineRef::stamp`.
  epoch: u64,

  // VT100 "scroll region" concept. Used by htop.
  scroll_start: usize,
  scroll_end:   usize,

  // Alternate screen. Used by most fullscreen apps. Disables scrolling while
  // active. This and `pages` are swapped when switching screens, so `pages` is
  // always the one in view.
  alt_pages:        PageList,
  alt_pin:          PinId,
  alt_screen:       bool,
  alt_cursor:       Cursor,
  alt_saved_cursor: Option<Cursor>,

  pub title: String,
  flags:     TerminalFlags,

  // Kitty keyboard protocol: the active flags, and the flags saved by `CSI >
  // flags u` pushes.
  kitty_flags: u8,
  kitty_stack: Vec<u8>,

  pending_writes:     Vec<u8>,
  default_foreground: [u8; 3],
  default_background: [u8; 3],
  charsets:           [Charset; 4],

  // Whether the parser is known to be between sequences, so printable ASCII can
  // skip it. This is conservative: it is false whenever we can't be sure. The
  // parser doesn't expose its state, so `Perform` callbacks that always leave
  // it in the ground state set this, and `advance` clears it for every byte
  // that goes through the parser.
  ground:        bool,
  ground_before: bool,

  // Mode 2026: the program is drawing a frame, and wants it shown all at once.
  synchronized: bool,
  // Set when that mode was just turned on, so `Terminal` can stop parsing and
  // hold the frame.
  sync_started: bool,
}

bitflags::bitflags! {
  pub(crate) struct TerminalFlags: u8 {
    const REPORT_MOUSE            = 1 << 0;
    const MOUSE_MOTION            = 1 << 1;
    const MOUSE_ALL_MOTION        = 1 << 2;
    const REPORT_FOCUS            = 1 << 3;
    const MOUSE_UTF8              = 1 << 4;
    const CURSOR_KEYS             = 1 << 5;
    const BRACKETED_PASTE         = 1 << 6;
    const KEYPAD_APPLICATION_MODE = 1 << 7;
  }
}

/// Kitty keyboard protocol flag: report keys like Ctrl+Enter with `CSI u`
/// escape codes.
pub(crate) const KITTY_DISAMBIGUATE: u8 = 1;
/// Kitty keyboard protocol flag: report key release and repeat events. We only
/// ever see presses, so this changes nothing.
#[allow(dead_code)]
pub(crate) const KITTY_REPORT_EVENTS: u8 = 2;
/// Kitty keyboard protocol flag: report the shifted key as an alternate.
pub(crate) const KITTY_ALTERNATE_KEYS: u8 = 4;
/// Kitty keyboard protocol flag: report every key as `CSI u`, even plain text.
pub(crate) const KITTY_ALL_AS_ESCAPES: u8 = 8;
/// Kitty keyboard protocol flag: include the typed text in `CSI u` reports.
pub(crate) const KITTY_ASSOCIATED_TEXT: u8 = 16;
/// The most keyboard mode pushes we remember, so a misbehaving program can't
/// grow the stack forever.
const KITTY_STACK_LIMIT: usize = 16;

#[derive(Clone, Copy)]
enum Charset {
  Ascii,
  LineDrawing,
}

impl Charset {
  pub fn map(self, c: char) -> char {
    match self {
      Charset::Ascii => c,
      Charset::LineDrawing => match c {
        '_' => ' ',
        '`' => '◆',
        'a' => '▒',
        'b' => '\u{2409}', // Symbol for horizontal tabulation
        'c' => '\u{240c}', // Symbol for form feed
        'd' => '\u{240d}', // Symbol for carriage return
        'e' => '\u{240a}', // Symbol for line feed
        'f' => '°',
        'g' => '±',
        'h' => '\u{2424}', // Symbol for newline
        'i' => '\u{240b}', // Symbol for vertical tabulation
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        _ => c,
      },
    }
  }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
  pub flags:      StyleFlags,
  pub foreground: Option<TerminalColor>,
  pub background: Option<TerminalColor>,
}

bitflags::bitflags! {
  #[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
  pub struct StyleFlags: u8 {
    const BOLD          = 1 << 0;
    const DIM           = 1 << 1;
    const ITALIC        = 1 << 2;
    const UNDERLINE     = 1 << 3;
    const BLINK         = 1 << 4;
    const INVERSE       = 1 << 5;
    const HIDDEN        = 1 << 6;
    const STRIKETHROUGH = 1 << 7;
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalColor {
  Builtin { color: BuiltinColor, bright: bool },
  Rgb { r: u8, g: u8, b: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinColor {
  Black,
  Red,
  Green,
  Yellow,
  Blue,
  Magenta,
  Cyan,
  White,
}

#[derive(Default, Copy, Clone, Debug, PartialEq, Eq)]
pub struct Position {
  pub row: usize,
  pub col: usize,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Size {
  pub rows: usize,
  pub cols: usize,
}

impl Terminal {
  /// Starts a shell on this machine, in `path`. Fails if the shell cannot be
  /// started, for example because `path` does not exist here.
  ///
  /// A thread reads the shell's output, so it is never held up by the ui.
  pub fn new_local(size: Size, path: &Path) -> io::Result<Self> {
    Terminal::with_pty(size, Pty::new(size, path)?)
  }

  /// A terminal on a process on this machine, read by its own thread. See
  /// `new_local`.
  pub fn with_pty(size: Size, pty: Pty) -> io::Result<Self> {
    let shared = Shared::new();
    let core = Core::new(size, shared.clone());
    let (reader, writer) = ReaderThread::spawn(pty.reader_file()?, core)?;

    Ok(Terminal { shared, backend: Backend::Threaded { reader, writer, pty }, colors: None })
  }

  /// A terminal on any host. Output is only read when `update` is called.
  pub fn with_host(size: Size, host: Box<dyn PtyHost>) -> Self {
    let shared = Shared::new();
    let core = Core::new(size, shared.clone());

    Terminal {
      shared,
      backend: Backend::Pumped {
        host,
        core,
        read_buf: vec![0; READ_SIZE].into_boxed_slice(),
        pending_output: false,
      },
      colors: None,
    }
  }

  #[cfg(test)]
  fn emu(&self) -> &Emulator {
    match &self.backend {
      Backend::Pumped { core, .. } => &core.emu,
      Backend::Threaded { .. } => panic!("the emulator belongs to the reader thread"),
    }
  }

  #[cfg(test)]
  fn emu_mut(&mut self) -> &mut Emulator {
    match &mut self.backend {
      Backend::Pumped { core, .. } => &mut core.emu,
      Backend::Threaded { .. } => panic!("the emulator belongs to the reader thread"),
    }
  }

  /// Gets the reader to look at what has been asked of it (a new size, a
  /// scroll position). A reader thread is woken up, and a pumped host is done
  /// on the spot.
  fn sync(&mut self) {
    match &mut self.backend {
      Backend::Threaded { reader, .. } => reader.poke(),
      Backend::Pumped { host, core, .. } => {
        if let Some(size) = core.apply_control() {
          host.resize(size);
        }
        core.publish();
      }
    }
  }

  /// Copies what is on screen into `screen`. Call this once per frame, before
  /// drawing. Lines that haven't changed since the last snapshot keep their
  /// `stamp`, and lines that have are marked as changed.
  pub fn snapshot(&mut self, screen: &mut Screen) {
    if let Backend::Pumped { .. } = &self.backend {
      self.sync();
    }
    self.shared.snapshot(screen);
  }

  /// Sets the rendered default colors reported to applications through OSC
  /// 10/11.
  pub fn set_default_colors(&mut self, foreground: [u8; 3], background: [u8; 3]) {
    // This is called every frame, so only bother the reader if it changed.
    if self.colors == Some((foreground, background)) {
      return;
    }
    self.colors = Some((foreground, background));

    self.shared.request_colors(foreground, background);
    self.sync();
  }

  pub fn has_pending_writes(&self) -> bool {
    match &self.backend {
      Backend::Pumped { host, .. } => host.has_pending_writes(),
      // The reader thread sends these as soon as the pty can take them.
      Backend::Threaded { .. } => false,
    }
  }

  pub fn current_dir(&self) -> PathBuf {
    match &self.backend {
      Backend::Pumped { host, .. } => host.current_dir(),
      Backend::Threaded { pty, .. } => pty.current_dir(),
    }
  }

  /// Sets a function to call when the terminal may have new output. It may be
  /// called from any thread, and is called at most once between snapshots.
  pub fn set_wake(&mut self, wake: Box<dyn Fn() + Send>) {
    match &mut self.backend {
      Backend::Pumped { host, .. } => host.set_wake(wake),
      Backend::Threaded { .. } => self.shared.set_wake(wake),
    }
  }

  pub fn set_size(&mut self, size: Size) {
    self.shared.request_resize(size);
    self.sync();
  }

  fn input_modes(&self) -> InputModes { self.shared.modes().input }
  fn mouse_modes(&self) -> MouseModes { self.shared.modes().mouse }

  fn write_keys(&mut self, bytes: Vec<u8>) {
    // Sending anything snaps the view back to the bottom.
    if self.shared.scroll_to_bottom() {
      self.sync();
    }

    match &mut self.backend {
      Backend::Pumped { host, .. } => host.write_bytes(&bytes),
      // Straight to the pty, so that a key doesn't wait for anything.
      Backend::Threaded { writer, .. } => writer.write(&bytes),
    }
  }

  pub fn perform_input(&mut self, c: char) {
    self.write_keys(keys::input_with(c, self.input_modes()));
  }
  pub fn perform_backspace(&mut self) {
    self.write_keys(keys::encode(keys::Key::Backspace, 0, self.input_modes()));
  }
  pub fn perform_delete(&mut self) { self.write_keys(keys::delete()); }
  pub fn perform_control(&mut self, b: u8) {
    self.write_keys(keys::control_with(b, self.input_modes()));
  }
  /// Sends Ctrl+Enter. Plain terminals can't tell this apart from Enter, so it
  /// only gets a distinct encoding if the program asked for it with the kitty
  /// keyboard protocol.
  pub fn perform_ctrl_enter(&mut self) { self.write_keys(keys::ctrl_enter(self.input_modes())); }
  pub fn perform_escape(&mut self) {
    self.write_keys(keys::encode(keys::Key::Escape, 0, self.input_modes()));
  }
  pub fn perform_tab(&mut self) {
    self.write_keys(keys::encode(keys::Key::Tab, 0, self.input_modes()));
  }
  pub fn perform_shift_tab(&mut self) {
    self.write_keys(keys::encode(keys::Key::Tab, keys::mods::SHIFT, self.input_modes()));
  }
  pub fn perform_up(&mut self) { self.write_keys(keys::arrow(Arrow::Up, self.input_modes())); }
  pub fn perform_down(&mut self) { self.write_keys(keys::arrow(Arrow::Down, self.input_modes())); }
  pub fn perform_left(&mut self) { self.write_keys(keys::arrow(Arrow::Left, self.input_modes())); }
  pub fn perform_right(&mut self) {
    self.write_keys(keys::arrow(Arrow::Right, self.input_modes()));
  }
  /// Report a mouse button press or release to the PTY.
  ///
  /// `button` is 0=left, 1=middle, 2=right. Only sent when mode 1000 is active.
  pub fn perform_mouse_button(&mut self, col: usize, row: usize, button: u8, pressed: bool) {
    if let Some(bytes) = mouse::button(self.mouse_modes(), col, row, button, pressed) {
      self.write_keys(bytes);
    }
  }

  /// Report a scroll-wheel event to the PTY.
  ///
  /// Only sent when mode 1000 is active.
  pub fn perform_mouse_scroll(&mut self, col: usize, row: usize, dy: i32) {
    let modes = self.shared.modes();
    if modes.mouse.reporting {
      if let Some(bytes) = mouse::scroll(modes.mouse, col, row, dy) {
        self.write_keys(bytes);
      }
    } else if !modes.alt_screen {
      self.shared.scroll(dy);
      self.sync();
    }
  }

  pub fn perform_paste(&mut self, s: &str) { self.write_keys(keys::paste(s, self.input_modes())); }

  pub fn maximum_offset(&self) -> usize { self.shared.scrollback_len() }
  pub fn viewport_offset(&self) -> usize { self.shared.viewport_offset() }

  pub fn is_fractional_scrolling(&self) -> bool {
    let modes = self.shared.modes();
    !modes.mouse.reporting && !modes.alt_screen
  }

  /// Report mouse motion to the PTY.
  ///
  /// `held` is the button currently held (0=left, 1=middle, 2=right), or None.
  /// Sent when mode 1002 (held button) or 1003 (all motion) is active.
  pub fn perform_mouse_move(&mut self, col: usize, row: usize, held: Option<u8>) {
    if let Some(bytes) = mouse::motion(self.mouse_modes(), col, row, held) {
      self.write_keys(bytes);
    }
  }

  /// Report a focus-in or focus-out event to the PTY.
  ///
  /// Only sent when mode 1004 is active.
  pub fn perform_focus_event(&mut self, focus: bool) {
    if let Some(bytes) = mouse::focus(self.mouse_modes(), focus) {
      self.write_keys(bytes);
    }
  }

  /// Whether the last `update` ran out of time before it read everything the
  /// host had, or is holding output back. The caller should call `update`
  /// again soon, as there will be no wakeup for that.
  ///
  /// Always false for a terminal with its own reader thread.
  pub fn has_pending_output(&self) -> bool {
    match &self.backend {
      Backend::Pumped { pending_output, .. } => *pending_output,
      Backend::Threaded { .. } => false,
    }
  }

  /// For a terminal made with `with_host`, reads and parses output from the
  /// host, for at most `UPDATE_BUDGET`. Returns true once the pty has closed.
  ///
  /// A terminal with its own reader thread has nothing to do here, but still
  /// reports whether the pty has closed.
  pub fn update(&mut self) -> bool {
    let Backend::Pumped { host, core, read_buf, pending_output } = &mut self.backend else {
      return self.shared.is_closed();
    };

    *pending_output = false;

    let start = Instant::now();
    loop {
      match host.read(read_buf) {
        // Ok(0) -> pty closed on macos
        Ok(0) => {
          core.close();
          return true;
        }
        // EIO error -> pty closed on linux
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => {
          core.close();
          return true;
        }

        Ok(n) => {
          host.write_bytes(&core.feed(&read_buf[..n]));

          if start.elapsed() >= UPDATE_BUDGET {
            *pending_output = true;
            break;
          }
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,

        Err(e) => {
          error!("failed to read from pty: {e}");
          break;
        }
      }
    }

    // Releases held output that is due.
    host.write_bytes(&core.tick());

    // Held output is released by a timeout, which nothing will wake us for.
    if core.deadline().is_some() {
      *pending_output = true;
    }

    host.flush();
    core.publish();

    false
  }
}

/// Feeds `bytes` to the parser. Runs of printable ASCII in the ground state
/// skip the parser, and are written straight into the grid.
///
/// Stops early after a byte that starts a synchronized update (`sync_started`),
/// and returns how many bytes were used.
pub(crate) fn advance(parser: &mut Parser, state: &mut TerminalState, bytes: &[u8]) -> usize {
  let mut i = 0;
  while i < bytes.len() {
    if state.ground {
      let run =
        bytes[i..].iter().position(|b| !(0x20..0x7f).contains(b)).unwrap_or(bytes.len() - i);
      if run > 0 {
        state.print_ascii(&bytes[i..i + run]);
        i += run;
        continue;
      }
    }

    advance_byte(parser, state, bytes[i]);
    i += 1;

    if state.sync_started {
      break;
    }
  }

  i
}

fn advance_byte(parser: &mut Parser, state: &mut TerminalState, byte: u8) {
  state.ground_before = state.ground;
  state.ground = false;
  parser.advance(state, byte);
}

impl TerminalState {
  /// The primary screen, with all of scrollback. This is `pages`, unless the
  /// alternate screen is in view.
  fn primary(&self) -> &PageList { if self.alt_screen { &self.alt_pages } else { &self.pages } }

  fn primary_mut(&mut self) -> &mut PageList {
    if self.alt_screen { &mut self.alt_pages } else { &mut self.pages }
  }

  /// Returns the line at `index` of scrollback followed by the screen, or
  /// `None` if out of range. Index 0 is the oldest line of scrollback.
  pub fn absolute_line(&self, index: usize) -> Option<LineRef<'_>> {
    let scrollback = self.scrollback_len();
    if index < scrollback {
      self.primary().scrollback_row(index)
    } else {
      self.pages.active_row(index - scrollback)
    }
  }

  /// A row of the screen that is in view.
  pub(crate) fn screen_line(&self, row: usize) -> Option<LineRef<'_>> { self.pages.active_row(row) }

  /// The number of lines of scrollback.
  pub fn scrollback_len(&self) -> usize { self.primary().scrollback_len() }

  /// How far the viewport is scrolled back. 0 is live.
  pub fn viewport_offset(&self) -> usize {
    let Some(pin) = self.viewport else { return 0 };
    let primary = self.primary();
    let (row, _) = primary.pin(pin);
    primary.scrollback_len().saturating_sub(row)
  }

  /// Scrolls the view back by `offset` lines, within scrollback. 0 follows the
  /// bottom. Afterwards the view stays on the same text, instead of following
  /// the bottom, until this is called again.
  pub(crate) fn set_viewport_offset(&mut self, offset: usize) {
    let scrollback = self.scrollback_len();
    let offset = offset.min(scrollback);
    if offset == 0 {
      self.clear_viewport();
      return;
    }

    let row = scrollback - offset;
    match self.viewport {
      Some(pin) => self.primary_mut().set_pin(pin, row, 0),
      None => self.viewport = Some(self.primary_mut().add_pin(row, 0)),
    }
  }

  fn clear_viewport(&mut self) {
    if let Some(pin) = self.viewport.take() {
      self.primary_mut().remove_pin(pin);
    }
  }

  /// Goes back to following the bottom if the view has ended up at the bottom,
  /// so that it doesn't get left behind when more lines are pushed.
  fn settle_viewport(&mut self) {
    if self.viewport.is_some() && self.viewport_offset() == 0 {
      self.clear_viewport();
    }
  }

  pub(crate) fn new(size: Size) -> Self {
    let mut pages = PageList::new(size.cols, size.rows);
    let cursor_pin = pages.add_pin_active(0, 0);
    let mut alt_pages = PageList::new(size.cols, size.rows);
    alt_pages.set_scrollback_limit(0);
    let alt_pin = alt_pages.add_pin_active(0, 0);

    TerminalState {
      pages,
      cursor_pin,
      cursor: Cursor::default(),
      saved_cursor: None,
      viewport: None,
      epoch: 0,
      scroll_start: 0,
      scroll_end: size.rows,
      size,

      alt_pages,
      alt_pin,
      alt_screen: false,
      alt_cursor: Cursor::default(),
      alt_saved_cursor: None,

      title: String::new(),
      flags: TerminalFlags::empty(),

      kitty_flags: 0,
      kitty_stack: vec![],

      pending_writes: vec![],
      default_foreground: [255; 3],
      default_background: [0; 3],
      charsets: [Charset::Ascii; 4],

      ground: true,
      ground_before: true,

      synchronized: false,
      sync_started: false,
    }
  }

  pub(crate) fn has_replies(&self) -> bool { !self.pending_writes.is_empty() }

  /// Starts a new batch of changes. Lines written after this get a new stamp.
  pub(crate) fn begin_frame(&mut self) {
    self.epoch += 1;
    self.pages.set_epoch(self.epoch);
    self.alt_pages.set_epoch(self.epoch);
  }

  pub(crate) fn resize(&mut self, size: Size) {
    if self.scroll_end == self.size.rows {
      self.scroll_end = size.rows;
    }
    self.size = size;

    resize_screen(&mut self.pages, self.cursor_pin, &mut self.cursor, size);
    resize_screen(&mut self.alt_pages, self.alt_pin, &mut self.alt_cursor, size);

    for cursor in [&mut self.saved_cursor, &mut self.alt_saved_cursor].into_iter().flatten() {
      cursor.pos.row = cursor.pos.row.min(size.rows - 1);
      cursor.pos.col = cursor.pos.col.min(size.cols - 1);
    }

    self.scroll_end = self.scroll_end.min(size.rows);
    if self.scroll_start >= self.scroll_end {
      self.scroll_start = 0;
      self.scroll_end = size.rows;
    }

    self.settle_viewport();
  }
}

/// Resizes a screen, keeping its cursor on the same text.
fn resize_screen(pages: &mut PageList, pin: PinId, cursor: &mut Cursor, size: Size) {
  let row = cursor.pos.row.min(pages.active_rows() - 1);
  let col = cursor.pos.col.min(pages.cols() - 1);
  pages.set_pin_active(pin, row, col);
  pages.resize(size.cols, size.rows, Some(pin));

  // A cursor that was waiting to wrap is just past the last character in its
  // row. If that character is no longer in the last column, it isn't waiting.
  let pos = pages.pin_active(pin).unwrap_or_default();
  cursor.pos = Position { row: pos.row.min(size.rows - 1), col: pos.col.min(size.cols - 1) };
  if cursor.pending_wrap && cursor.pos.col + 1 < size.cols {
    cursor.pos.col += 1;
    cursor.pending_wrap = false;
  }
}

impl Default for Cursor {
  fn default() -> Self {
    Cursor {
      pos:          Position::default(),
      visible:      true,
      insert:       false,
      line_feed:    false,
      blink:        false,
      shape:        CursorShape::Block,
      auto_wrap:    true,
      pending_wrap: false,
      style:        Default::default(),

      active_charset: 0,
    }
  }
}

impl Deref for Cursor {
  type Target = Position;
  fn deref(&self) -> &Self::Target { &self.pos }
}
impl DerefMut for Cursor {
  fn deref_mut(&mut self) -> &mut Self::Target { &mut self.pos }
}
