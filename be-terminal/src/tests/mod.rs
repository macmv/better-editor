use std::{
  cell::RefCell,
  collections::VecDeque,
  fmt::Write as _,
  io,
  path::PathBuf,
  rc::Rc,
  time::{Duration, Instant},
};

use anstyle_parse::{Parser, Utf8Parser};
use expect_test::Expect;

use crate::{BuiltinColor, Lines, Position, PtyHost, Screen, Size, Terminal, TerminalState};

// --- Sequence builder ---

struct Seq(String);

fn s() -> Seq { Seq(String::new()) }

macro_rules! helper {
  ($name:ident($($arg:ident:$ty:ty),*) = ($($expr:expr),*)) => {
    fn $name(mut self, $($arg: $ty),*) -> Self {
      write!(self.0, $($expr),*).unwrap();
      self
    }
  };
  ($name:ident($($arg:ident:$ty:ty),*) = $expr:expr) => {
    fn $name(mut self, $($arg: $ty),*) -> Self {
      write!(self.0, $expr).unwrap();
      self
    }
  };
}

#[allow(dead_code)]
impl Seq {
  fn print(mut self, s: &str) -> Self {
    self.0.push_str(s);
    self
  }

  helper!(crlf() = "\r\n");
  helper!(move_to(row: usize, col: usize) = ("\x1b[{};{}H", row + 1, col + 1));
  helper!(move_up(n: usize) = "\x1b[{n}A");
  helper!(move_down(n: usize) = "\x1b[{n}B");
  helper!(move_right(n: usize) = "\x1b[{n}C");
  helper!(move_left(n: usize) = "\x1b[{n}D");
  helper!(move_home() = "\x1b[H");
  helper!(clear_to_eol() = "\x1b[K");
  helper!(clear_screen() = "\x1b[2J");
  helper!(reset_style() = "\x1b[0m");
  helper!(bold() = "\x1b[1m");
  helper!(set_fg(color: BuiltinColor) = ("\x1b[{}m", fg_code(color)));
  helper!(set_bg(color: BuiltinColor) = ("\x1b[{}m", bg_code(color)));
}

fn fg_code(color: BuiltinColor) -> u8 {
  match color {
    BuiltinColor::Black => 30,
    BuiltinColor::Red => 31,
    BuiltinColor::Green => 32,
    BuiltinColor::Yellow => 33,
    BuiltinColor::Blue => 34,
    BuiltinColor::Magenta => 35,
    BuiltinColor::Cyan => 36,
    BuiltinColor::White => 37,
  }
}

fn bg_code(color: BuiltinColor) -> u8 {
  match color {
    BuiltinColor::Black => 40,
    BuiltinColor::Red => 41,
    BuiltinColor::Green => 42,
    BuiltinColor::Yellow => 43,
    BuiltinColor::Blue => 44,
    BuiltinColor::Magenta => 45,
    BuiltinColor::Cyan => 46,
    BuiltinColor::White => 47,
  }
}

struct Vt {
  state:  TerminalState,
  parser: Parser,
}

#[test]
fn default_color_queries_report_rendered_colors() {
  let mut vt = Vt::new(3, 80);
  vt.state.default_foreground = [240, 230, 220];
  vt.state.default_background = [24, 20, 36];
  // Codex queries both colors before choosing its composer background.
  // Preserve the query's terminator, whether ST or BEL.
  vt.feed_bytes(b"\x1b]10;?\x1b\\\x1b]11;?\x07");
  assert_eq!(
    vt.state.pending_writes,
    b"\x1b]10;rgb:f0f0/e6e6/dcdc\x1b\\\x1b]11;rgb:1818/1414/2424\x07"
  );
}

#[test]
fn cursor_shape() {
  use crate::CursorShape::*;
  let mut vt = Vt::new(3, 80);
  assert_eq!(vt.state.cursor.shape, Block);
  for (seq, shape, blink) in [
    (&b"\x1b[6 q"[..], Bar, false),
    (b"\x1b[5 q", Bar, true),
    (b"\x1b[4 q", Underline, false),
    (b"\x1b[2 q", Block, false),
    (b"\x1b[0 q", Block, true),
  ] {
    vt.feed_bytes(seq);
    assert_eq!((vt.state.cursor.shape, vt.state.cursor.blink), (shape, blink));
  }
}

impl Vt {
  fn new(rows: usize, cols: usize) -> Self {
    Vt { state: TerminalState::new(Size { rows, cols }), parser: Parser::<Utf8Parser>::new() }
  }

  fn feed(&mut self, seq: Seq) { self.feed_bytes(seq.0.as_bytes()); }

  fn feed_bytes(&mut self, bytes: &[u8]) {
    crate::advance(&mut self.parser, &mut self.state, bytes);
  }

  /// Feeds every byte through the parser, without the printable ASCII fast
  /// path.
  fn feed_slow(&mut self, bytes: &[u8]) {
    for &b in bytes {
      self.parser.advance(&mut self.state, b);
    }
  }

  fn render(&self) -> String {
    let size = self.state.size;
    let cursor = self.state.cursor.pos;

    let mut out = String::new();
    for row in 0..size.rows {
      let line = self.state.screen_line(row).unwrap();
      out.push('|');
      let mut s = line.to_string();
      if row == cursor.row {
        s.replace_range(cursor.col..cursor.col + 1, "🮙");
      }
      out.push_str(&s);
      out.push_str("|\n");
    }

    out
  }

  fn check(&self, expect: Expect) { expect.assert_eq(&self.render()); }

  fn cursor(&self) -> (usize, usize) { (self.state.cursor.row, self.state.cursor.col) }
}

fn check(seq: Seq, expect: Expect) {
  let mut vt = Vt::new(2, 16);
  vt.feed(seq);
  vt.check(expect);
}

#[test]
fn kitty_keyboard_flags() {
  let mut vt = Vt::new(2, 16);
  assert_eq!(vt.state.kitty_flags, 0);

  vt.feed_bytes(b"\x1b[>1u");
  assert_eq!(vt.state.kitty_flags, 1);

  vt.feed_bytes(b"\x1b[?u");
  assert_eq!(vt.state.pending_writes, b"\x1b[?1u");

  vt.feed_bytes(b"\x1b[>0u");
  assert_eq!(vt.state.kitty_flags, 0);

  vt.feed_bytes(b"\x1b[<u");
  assert_eq!(vt.state.kitty_flags, 1);

  vt.feed_bytes(b"\x1b[=8;2u");
  assert_eq!(vt.state.kitty_flags, 9);
  vt.feed_bytes(b"\x1b[=1;3u");
  assert_eq!(vt.state.kitty_flags, 8);

  // Popping more than was pushed resets to 0.
  vt.feed_bytes(b"\x1b[<5u");
  assert_eq!(vt.state.kitty_flags, 0);
}

#[test]
fn plain_text() {
  check(
    s().print("hello world"),
    expect![@r#"
      |hello world🮙    |
      |                |
    "#],
  );
}

#[test]
fn newline() {
  check(
    s().print("hello").crlf().print("world"),
    expect![@r#"
      |hello           |
      |world🮙          |
    "#],
  );
}

#[test]
fn cursor_home() {
  let mut vt = Vt::new(2, 16);
  vt.feed(s().move_to(1, 9));
  assert_eq!(vt.cursor(), (1, 9));
  vt.feed(s().move_left(1));
  assert_eq!(vt.cursor(), (1, 8));
  vt.feed(s().move_up(1));
  assert_eq!(vt.cursor(), (0, 8));
  vt.feed(s().move_down(1));
  assert_eq!(vt.cursor(), (1, 8));
  vt.feed(s().move_home());
  assert_eq!(vt.cursor(), (0, 0));
}

#[test]
fn text_at_position() {
  check(
    s().move_to(2, 9).print("hello"),
    expect![@r#"
      |                |
      |         hello🮙 |
    "#],
  );
}

#[test]
fn clear_to_eol() {
  check(
    s().print("hello").move_left(3).clear_to_eol(),
    expect![@r#"
      |he🮙             |
      |                |
    "#],
  );
}

#[test]
fn sgr_no_effect_on_content() {
  check(
    s().set_fg(BuiltinColor::Red).print("hello").reset_style().print(" world"),
    expect![@r#"
      |hello world🮙    |
      |                |
    "#],
  );
}

#[test]
fn line_wrap() {
  let mut vt = Vt::new(3, 5);
  vt.feed(s().print("helloX"));
  vt.check(expect![@r#"
    |hello|
    |X🮙   |
    |     |
  "#]);
}

#[test]
fn pending_wrap_cursor() {
  let mut vt = Vt::new(2, 5);
  vt.feed(s().print("hell"));
  vt.check(expect![@r#"
    |hell🮙|
    |     |
  "#]);
  vt.feed(s().print("o"));
  vt.check(expect![@r#"
    |hell🮙|
    |     |
  "#]);
  vt.feed(s().print("X"));
  vt.check(expect![@r#"
    |hello|
    |X🮙   |
  "#]);
}

/// Repro for nvim's cursorline not clearing on scroll in a vertical split.
///
/// nvim redraws the old cursorline row by setting the normal background and
/// emitting ECH (`CSI n X`) to blank the cells, relying on the terminal to
/// fill them with the current background (bce). We only replace the chars, so
/// the old cursorline background is left behind.
#[test]
fn erase_chars_uses_current_background() {
  let mut vt = Vt::new(2, 16);
  vt.feed(s().set_bg(BuiltinColor::Red).print("line 2          "));
  vt.feed(s().move_to(0, 0).reset_style().set_bg(BuiltinColor::Blue).print("\x1b[8X"));

  let line = vt.state.screen_line(0).unwrap();
  let bgs: Vec<_> = line.specific_styles(|_, style| style.background).collect();
  let color = |color| Some(crate::TerminalColor::Builtin { color, bright: false });
  // Cells 0..8 were erased with a blue background; the rest are untouched.
  assert_eq!(bgs, vec![(color(BuiltinColor::Blue), 8), (color(BuiltinColor::Red), 16)]);
}

fn key(vt: &Vt, row: usize) -> (u64, u64) {
  let line = vt.state.screen_line(row).unwrap();
  (line.id(), line.stamp())
}

#[test]
fn untouched_lines_keep_their_stamp() {
  let mut vt = Vt::new(3, 8);
  vt.state.begin_frame();
  vt.feed(s().print("a").crlf().print("b"));
  let (a, b, c) = (key(&vt, 0), key(&vt, 1), key(&vt, 2));

  vt.state.begin_frame();
  vt.feed(s().move_to(1, 1).print("x"));
  assert_eq!(key(&vt, 0), a);
  assert_eq!(key(&vt, 2), c);
  // Same line, new contents.
  assert_eq!(key(&vt, 1).0, b.0);
  assert_ne!(key(&vt, 1).1, b.1);
}

#[test]
fn scrolling_moves_ids_with_the_text() {
  let mut vt = Vt::new(3, 8);
  vt.state.begin_frame();
  vt.feed(s().print("a").crlf().print("b").crlf().print("c"));
  let (b, c) = (key(&vt, 1), key(&vt, 2));

  vt.state.begin_frame();
  vt.feed(s().crlf().print("d"));
  // "b" and "c" moved up a row, and weren't touched.
  assert_eq!(key(&vt, 0), b);
  assert_eq!(key(&vt, 1), c);
  // The new bottom line has a fresh id, and "a" is in scrollback.
  assert!(![b.0, c.0].contains(&key(&vt, 2).0));
  assert_eq!(vt.state.scrollback_len(), 1);
  assert_eq!(vt.state.absolute_line(0).unwrap().to_string().trim_end(), "a");
}

#[test]
fn scrollback_is_capped() {
  let mut vt = Vt::new(2, 4);
  for i in 0..crate::SCROLLBACK_LIMIT + 50 {
    vt.feed(s().print(&format!("{}", i % 10)).crlf());
  }
  assert_eq!(vt.state.scrollback_len(), crate::SCROLLBACK_LIMIT);
  // The first line only reaches scrollback on the second linefeed, so there are
  // LIMIT + 49 lines in total. The oldest 49 were dropped, which makes line
  // 49 (printed as "9") the oldest.
  assert_eq!(vt.state.absolute_line(0).unwrap().to_string().trim_end(), "9");
  assert_eq!(vt.state.absolute_line(1).unwrap().to_string().trim_end(), "0");
}

// --- Resize and reflow ---

fn text_of(state: &TerminalState, index: usize) -> String {
  state.absolute_line(index).unwrap().to_string().trim_end().to_string()
}

#[test]
fn resize_reflows_a_long_line_and_the_cursor() {
  let mut emu = crate::Emulator::new(Size { rows: 4, cols: 10 });
  emu.feed(b"abcdefghijklmnopqrst12");
  assert_eq!(emu.lines(), ["abcdefghij", "klmnopqrst", "12"]);
  assert_eq!(emu.state().cursor.pos, Position { row: 2, col: 2 });

  emu.resize(Size { rows: 4, cols: 5 });
  assert_eq!(emu.lines(), ["abcde", "fghij", "klmno", "pqrst", "12"]);
  // The cursor stays just after the "2".
  let cursor = emu.state().cursor.pos;
  assert_eq!(cursor.col, 2);
  assert_eq!(text_of(emu.state(), emu.state().scrollback_len() + cursor.row), "12");

  emu.resize(Size { rows: 4, cols: 10 });
  assert_eq!(emu.lines(), ["abcdefghij", "klmnopqrst", "12"]);
  assert_eq!(emu.state().cursor.pos, Position { row: 2, col: 2 });

  emu.resize(Size { rows: 4, cols: 30 });
  assert_eq!(emu.lines(), ["abcdefghijklmnopqrst12"]);
  assert_eq!(emu.state().cursor.pos, Position { row: 0, col: 22 });

  // Typing continues where the cursor is.
  emu.feed(b"!");
  assert_eq!(emu.lines(), ["abcdefghijklmnopqrst12!"]);
}

#[test]
fn resize_keeps_a_pending_wrap_after_the_last_character() {
  let mut emu = crate::Emulator::new(Size { rows: 3, cols: 4 });
  emu.feed(b"abcd");
  assert!(emu.state().cursor.pending_wrap);

  emu.resize(Size { rows: 3, cols: 8 });
  assert!(!emu.state().cursor.pending_wrap);
  assert_eq!(emu.state().cursor.pos, Position { row: 0, col: 4 });
  emu.feed(b"e");
  assert_eq!(emu.lines(), ["abcde"]);
}

#[test]
fn shrinking_rows_keeps_content_in_scrollback() {
  let mut emu = crate::Emulator::new(Size { rows: 5, cols: 6 });
  emu.feed(b"1\r\n2\r\n3\r\n4\r\n5");
  assert_eq!(emu.state().scrollback_len(), 0);

  emu.resize(Size { rows: 3, cols: 6 });
  assert_eq!(emu.state().scrollback_len(), 2);
  assert_eq!(emu.lines(), ["1", "2", "3", "4", "5"]);
  assert_eq!(emu.state().cursor.pos, Position { row: 2, col: 1 });
  assert_eq!(emu.screen_line(2).unwrap().to_string().trim_end(), "5");

  // Growing again pulls the lines back, with the cursor still on the "5".
  emu.resize(Size { rows: 5, cols: 6 });
  assert_eq!(emu.state().scrollback_len(), 0);
  assert_eq!(emu.state().cursor.pos, Position { row: 4, col: 1 });
  assert_eq!(emu.lines(), ["1", "2", "3", "4", "5"]);
}

#[test]
fn viewport_stays_on_the_same_text() {
  let mut vt = Vt::new(3, 10);
  for i in 0..20 {
    vt.feed_bytes(format!("line{i}\r\n").as_bytes());
  }
  vt.state.set_viewport_offset(5);
  let top =
    |state: &TerminalState| text_of(state, state.scrollback_len() - state.viewport_offset());
  let want = top(&vt.state);
  assert_eq!(vt.state.viewport_offset(), 5);

  // New output doesn't move the view.
  vt.feed_bytes(b"more\r\nand more\r\n");
  assert_eq!(vt.state.viewport_offset(), 7);
  assert_eq!(top(&vt.state), want);

  // Reflowing and changing the height doesn't either.
  for size in [Size { rows: 3, cols: 4 }, Size { rows: 6, cols: 3 }, Size { rows: 4, cols: 10 }] {
    vt.state.resize(size);
    // A narrower screen cuts the line, so the top of the view may only show the
    // start of it.
    assert!(want.starts_with(&top(&vt.state)), "{size:?}: {:?}", top(&vt.state));
    assert!(!top(&vt.state).is_empty(), "{size:?}");
  }
  assert_eq!(top(&vt.state), want);

  // A view at the bottom keeps following it.
  vt.state.set_viewport_offset(0);
  vt.feed_bytes(b"last\r\n");
  assert_eq!(vt.state.viewport_offset(), 0);
}

#[test]
fn viewport_is_clamped_when_scrollback_is_pruned() {
  let mut vt = Vt::new(2, 4);
  for i in 0..crate::SCROLLBACK_LIMIT + 5 {
    vt.feed(s().print(&format!("{}", i % 10)).crlf());
  }
  vt.state.set_viewport_offset(usize::MAX);
  assert_eq!(vt.state.viewport_offset(), crate::SCROLLBACK_LIMIT);
  vt.feed(s().print("x").crlf().print("y").crlf());
  assert_eq!(vt.state.viewport_offset(), crate::SCROLLBACK_LIMIT);
}

#[test]
fn soft_wrap_is_marked_where_text_wraps() {
  let wrapped =
    |vt: &Vt| (0..3).map(|r| vt.state.screen_line(r).unwrap().wrapped()).collect::<Vec<_>>();

  // The fast path.
  let mut vt = Vt::new(3, 4);
  vt.feed_bytes(b"abcdefgh");
  assert_eq!(wrapped(&vt), [true, false, false]);

  // The parser.
  let mut vt = Vt::new(3, 4);
  vt.feed_slow(b"abcdefgh");
  assert_eq!(wrapped(&vt), [true, false, false]);

  // A line that exactly fits is not wrapped until more text arrives, and a
  // newline is never a wrap.
  let mut vt = Vt::new(3, 4);
  vt.feed_bytes(b"abcd");
  assert_eq!(wrapped(&vt), [false, false, false]);
  vt.feed_bytes(b"\r\nef");
  assert_eq!(wrapped(&vt), [false, false, false]);

  // Wrapping at the bottom of the screen marks the line that scrolls off.
  let mut vt = Vt::new(2, 4);
  vt.feed_bytes(b"abcdefghij");
  assert_eq!(vt.state.scrollback_len(), 1);
  assert!(vt.state.absolute_line(0).unwrap().wrapped());
  assert_eq!(text_of(&vt.state, 0), "abcd");
}

// --- Fast path ---

#[test]
fn ascii_fast_path_wraps() {
  let mut vt = Vt::new(3, 4);
  vt.feed(s().print("abcdefghij"));
  vt.check(expect![@r#"
    |abcd|
    |efgh|
    |ij🮙 |
  "#]);
}

#[test]
fn ascii_fast_path_stops_at_the_last_column() {
  let mut vt = Vt::new(2, 4);
  // Without autowrap, everything after the last column overwrites it.
  vt.feed(s().print("\x1b[?7l").print("abcdef").move_to(1, 0));
  vt.check(expect![@r#"
    |abcf|
    |🮙   |
  "#]);
}

struct Rng(u64);

impl Rng {
  fn next(&mut self) -> u64 {
    self.0 ^= self.0 << 13;
    self.0 ^= self.0 >> 7;
    self.0 ^= self.0 << 17;
    self.0
  }

  fn below(&mut self, n: usize) -> usize { (self.next() % n as u64) as usize }
}

/// Pieces of output that exercise the parser's states: text, controls, and
/// sequences that are complete, cut short, or cancelled.
const PIECES: &[&str] = &[
  "hello world",
  "x",
  "                    ",
  "\r\n",
  "\r",
  "\n",
  "\t",
  "\x08",
  "\x7f",
  "\x07",
  "\x0e",
  "\x0f",
  "\x1b(0",
  "\x1b(B",
  "lqqqk",
  "caf\u{e9}",
  "\u{2500}\u{2502}",
  "\x1b[1m",
  "\x1b[31m",
  "\x1b[38;2;1;2;3m",
  "\x1b[0m",
  "\x1b[7m",
  "\x1b[2;3H",
  "\x1b[H",
  "\x1b[K",
  "\x1b[2K",
  "\x1b[J",
  "\x1b[2J",
  "\x1b[3A",
  "\x1b[2C",
  "\x1b[@",
  "\x1b[3P",
  "\x1b[L",
  "\x1b[M",
  "\x1b[S",
  "\x1b[T",
  "\x1b[2;4r",
  "\x1b[r",
  "\x1b[4h",
  "\x1b[4l",
  "\x1b[?7l",
  "\x1b[?7h",
  "\x1b[?1049h",
  "\x1b[?1049l",
  "\x1bM",
  "\x1b7",
  "\x1b8",
  "\x1b]0;title\x07",
  "\x1b]0;title\x1b\\",
  "\x1b]0;cut short",
  "\x1bP1$rtext\x1b\\",
  "\x1b[3",
  "\x1b[",
  "\x1b",
  "\x18",
  "\x1a",
];

/// Bytes that aren't valid utf-8 on their own: an invalid byte, and the start
/// of a character.
const RAW_PIECES: &[&[u8]] = &[b"\xff", b"\xc3"];

#[test]
fn ascii_fast_path_matches_the_parser() {
  for seed in 1..200u64 {
    let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));

    let mut bytes = vec![];
    for _ in 0..rng.below(80) + 1 {
      if rng.below(16) == 0 {
        bytes.extend_from_slice(RAW_PIECES[rng.below(RAW_PIECES.len())]);
      } else {
        bytes.extend_from_slice(PIECES[rng.below(PIECES.len())].as_bytes());
      }
    }

    let mut fast = Vt::new(4, 10);
    let mut slow = Vt::new(4, 10);

    // Split the input at random places, as reads from a pty would.
    let mut rest = &bytes[..];
    while !rest.is_empty() {
      let n = (rng.below(24) + 1).min(rest.len());
      fast.feed_bytes(&rest[..n]);
      rest = &rest[n..];
    }
    slow.feed_slow(&bytes);

    let rows = |vt: &Vt| {
      (0..4).map(|row| vt.state.screen_line(row).unwrap().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(
      rows(&fast),
      rows(&slow),
      "seed {seed}, input {:?}",
      String::from_utf8_lossy(&bytes)
    );
    assert_eq!(fast.cursor(), slow.cursor(), "seed {seed}");
    assert_eq!(fast.state.cursor.pending_wrap, slow.state.cursor.pending_wrap, "seed {seed}");
    assert_eq!(fast.state.scrollback_len(), slow.state.scrollback_len(), "seed {seed}");

    for row in 0..4 {
      let styles = |vt: &Vt| {
        vt.state.screen_line(row).unwrap().specific_styles(|_, style| style).collect::<Vec<_>>()
      };
      assert_eq!(styles(&fast), styles(&slow), "seed {seed}, row {row}");
    }
  }
}

// --- Synchronized updates ---

#[derive(Clone, Default)]
struct Script {
  chunks:  Rc<RefCell<VecDeque<Vec<u8>>>>,
  written: Rc<RefCell<Vec<u8>>>,
}

impl Script {
  fn send(&self, s: &str) { self.chunks.borrow_mut().push_back(s.as_bytes().to_vec()); }
}

struct FakeHost(Script);

impl PtyHost for FakeHost {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    let Some(chunk) = self.0.chunks.borrow_mut().pop_front() else {
      return Err(io::ErrorKind::WouldBlock.into());
    };
    buf[..chunk.len()].copy_from_slice(&chunk);
    Ok(chunk.len())
  }

  fn write_bytes(&mut self, bytes: &[u8]) { self.0.written.borrow_mut().extend_from_slice(bytes); }
  fn has_pending_writes(&self) -> bool { false }
  fn flush(&mut self) {}
  fn resize(&mut self, _size: Size) {}
  fn current_dir(&self) -> PathBuf { PathBuf::from("/") }
  fn set_wake(&mut self, _wake: Box<dyn Fn() + Send>) {}
}

fn terminal() -> (Terminal, Script) {
  let script = Script::default();
  let term = Terminal::with_host(Size { rows: 3, cols: 8 }, Box::new(FakeHost(script.clone())));
  (term, script)
}

fn row(term: &Terminal, row: usize) -> String {
  term.emu().state.screen_line(row).unwrap().to_string().trim_end().to_string()
}

const BSU: &str = "\x1b[?2026h";
const ESU: &str = "\x1b[?2026l";

#[test]
fn synchronized_update_is_shown_all_at_once() {
  let (mut term, script) = terminal();

  script.send(&format!("before{BSU}\x1b[1;1Hone"));
  term.update();
  // Nothing after the start of the update is visible yet.
  assert_eq!(row(&term, 0), "before");
  assert!(term.has_pending_output());

  script.send("\x1b[2;1Htwo");
  term.update();
  assert_eq!(row(&term, 0), "before");
  assert_eq!(row(&term, 1), "");

  script.send(&format!("\x1b[3;1Hthree{ESU}!!"));
  term.update();
  assert_eq!(row(&term, 0), "oneore");
  assert_eq!(row(&term, 1), "two");
  assert_eq!(row(&term, 2), "three!!");
  assert!(!term.has_pending_output());
}

#[test]
fn synchronized_update_end_split_across_reads() {
  let (mut term, script) = terminal();

  script.send(&format!("{BSU}hi\x1b[?20"));
  term.update();
  assert_eq!(row(&term, 0), "");

  script.send("26l");
  term.update();
  assert_eq!(row(&term, 0), "hi");
}

#[test]
fn synchronized_updates_in_one_read() {
  let (mut term, script) = terminal();

  // The second update is never finished, so it stays held.
  script.send(&format!("{BSU}a{ESU}{BSU}b"));
  term.update();
  assert_eq!(row(&term, 0), "a");
  assert!(term.has_pending_output());

  script.send(ESU);
  term.update();
  assert_eq!(row(&term, 0), "ab");
}

#[test]
fn unfinished_synchronized_update_times_out() {
  let (mut term, script) = terminal();

  script.send(&format!("{BSU}stuck"));
  term.update();
  assert_eq!(row(&term, 0), "");

  term.emu_mut().hold_deadline = Some(Instant::now() - Duration::from_millis(1));
  term.update();
  assert_eq!(row(&term, 0), "stuck");
  assert!(!term.has_pending_output());
  assert!(!term.emu().state.synchronized);
}

#[test]
fn synchronized_update_mode_can_be_queried() {
  let (mut term, script) = terminal();

  script.send("\x1b[?2026$p");
  term.update();
  assert_eq!(script.written.borrow().as_slice(), b"\x1b[?2026;2$y");

  script.written.borrow_mut().clear();
  script.send(&format!("{BSU}\x1b[?2026$p"));
  term.update();
  // The query is held with the rest of the update, so it is answered when the
  // update ends.
  assert_eq!(script.written.borrow().as_slice(), b"");
  script.send(ESU);
  term.update();
  assert_eq!(script.written.borrow().as_slice(), b"\x1b[?2026;1$y");
}

// --- Emulator ---

#[test]
fn emulator_feed_and_replies() {
  let mut emu = crate::Emulator::new(Size { rows: 3, cols: 8 });
  emu.feed(b"hi\x1b[6n");
  assert_eq!(emu.state().screen_line(0).unwrap().to_string().trim_end(), "hi");
  assert_eq!(emu.take_replies(), b"\x1b[1;3R");
  assert!(emu.take_replies().is_empty());

  // Queries are answered after a split read too.
  emu.feed(b"\x1b[?20");
  emu.feed(b"26$p");
  assert_eq!(emu.take_replies(), b"\x1b[?2026;2$y");
}

#[test]
fn emulator_synchronized_update_held() {
  let mut emu = crate::Emulator::new(Size { rows: 3, cols: 8 });
  emu.feed(format!("{BSU}abc").as_bytes());
  assert!(emu.is_holding());
  assert_eq!(emu.state().screen_line(0).unwrap().to_string().trim_end(), "");
  emu.feed(ESU.as_bytes());
  assert!(!emu.is_holding());
  assert_eq!(emu.state().screen_line(0).unwrap().to_string().trim_end(), "abc");
}

#[test]
fn emulator_used_rows() {
  let mut emu = crate::Emulator::new(Size { rows: 4, cols: 8 });
  assert_eq!(emu.used_rows(), 1);
  emu.feed(b"a\r\nb");
  assert_eq!(emu.used_rows(), 2);
  // Content below the cursor counts.
  emu.feed(b"\x1b[4;1Hx\x1b[1;1H");
  assert_eq!(emu.used_rows(), 4);
  emu.feed(b"\x1b[2J\x1b[H");
  assert_eq!(emu.used_rows(), 1);

  // Scrollback counts in full.
  emu.feed(b"1\r\n2\r\n3\r\n4\r\n5\r\n6");
  assert_eq!(emu.state().scrollback_len(), 2);
  assert_eq!(emu.used_rows(), 6);
}

#[test]
fn emulator_alt_screen_and_modes() {
  let mut emu = crate::Emulator::new(Size { rows: 4, cols: 8 });
  assert!(!emu.alt_screen());
  emu.feed(b"\x1b[?1049h");
  assert!(emu.alt_screen());
  assert_eq!(emu.used_rows(), 4);
  emu.feed(b"\x1b[?1049l");
  assert!(!emu.alt_screen());

  assert_eq!(emu.mouse_mode(), crate::MouseMode::None);
  emu.feed(b"\x1b[?1000h");
  assert_eq!(emu.mouse_mode(), crate::MouseMode::Press);
  assert!(emu.mouse_reporting());
  emu.feed(b"\x1b[?1002h");
  assert_eq!(emu.mouse_mode(), crate::MouseMode::Drag);
  emu.feed(b"\x1b[?1003h");
  assert_eq!(emu.mouse_mode(), crate::MouseMode::Motion);

  assert!(!emu.bracketed_paste());
  emu.feed(b"\x1b[?2004h\x1b[?1h");
  assert!(emu.bracketed_paste());
  assert!(emu.application_cursor_keys());
  emu.feed(b"\x1b[>1u");
  assert!(emu.kitty_disambiguate());
}

// --- Pty ---

mod pty {
  use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, Instant},
  };

  use crate::{Pty, PtyHost, Size, SpawnSpec};

  fn sh(script: &str) -> Option<Pty> {
    if !Path::new("/bin/sh").exists() {
      return None;
    }
    Some(
      Pty::spawn(SpawnSpec {
        program:   "/bin/sh".into(),
        args:      vec!["-c".into(), script.into()],
        env:       vec![("FOO".into(), "bar".into())],
        clear_env: false,
        cwd:       PathBuf::from("/"),
        size:      Size { rows: 4, cols: 40 },
      })
      .unwrap(),
    )
  }

  /// Reads until EOF, returning the output and how long EOF took.
  fn read_to_eof(pty: &mut Pty) -> (Vec<u8>, Duration) {
    let start = Instant::now();
    let mut out = vec![];
    let mut buf = [0u8; 1024];
    loop {
      assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for EOF");
      match pty.read(&mut buf) {
        Ok(0) => break,
        Ok(n) => out.extend_from_slice(&buf[..n]),
        Err(e) if e.kind() == ErrorKind::WouldBlock => {
          std::thread::sleep(Duration::from_millis(5));
        }
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => break,
        Err(e) => panic!("{e}"),
      }
    }
    (out, start.elapsed())
  }

  fn wait_status(pty: &mut Pty) -> Option<i32> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
      if let Some(s) = pty.exit_status() {
        return Some(s);
      }
      std::thread::sleep(Duration::from_millis(5));
    }
    None
  }

  #[test]
  fn exit_status_and_env() {
    let Some(mut pty) = sh("echo $FOO; pwd; exit 3") else { return };
    let (out, _) = read_to_eof(&mut pty);
    assert_eq!(String::from_utf8_lossy(&out).replace("\r\n", "\n"), "bar\n/\n");
    assert_eq!(wait_status(&mut pty), Some(3));
    assert_eq!(pty.exit_status(), Some(3));
  }

  // Linux hangs up the pty when the session leader (the direct child) exits, so
  // EOF does not wait for background children, but output the leader wrote
  // before exiting is still delivered.
  #[test]
  fn eof_when_session_leader_exits_with_background_child() {
    let Some(mut pty) = sh("echo hi; sleep 1 &") else { return };
    let (out, _) = read_to_eof(&mut pty);
    assert_eq!(String::from_utf8_lossy(&out).replace("\r\n", "\n"), "hi\n");
    assert_eq!(wait_status(&mut pty), Some(0));
  }

  #[test]
  fn eof_after_plain_exit() {
    let Some(mut pty) = sh("true") else { return };
    let (_, took) = read_to_eof(&mut pty);
    assert!(took < Duration::from_secs(5));
    assert_eq!(wait_status(&mut pty), Some(0));
  }

  #[test]
  fn signal_kills_process_group() {
    let Some(mut pty) = sh("sleep 30") else { return };
    assert_eq!(pty.exit_status(), None);
    pty.signal(libc::SIGTERM);
    assert_eq!(wait_status(&mut pty), Some(128 + libc::SIGTERM));
    // The background sleep dies with the group, so EOF follows.
    let (_, took) = read_to_eof(&mut pty);
    assert!(took < Duration::from_secs(5));
  }
}

// --- A terminal with a reader thread ---

mod threaded {
  use std::{
    path::PathBuf,
    time::{Duration, Instant},
  };

  use crate::{Lines, Pty, Screen, Size, SpawnSpec, Terminal};

  fn sh(script: &str) -> Terminal {
    let size = Size { rows: 4, cols: 40 };
    let pty = Pty::spawn(SpawnSpec {
      program: "/bin/sh".into(),
      args: vec!["-c".into(), script.into()],
      env: vec![],
      clear_env: false,
      cwd: PathBuf::from("/"),
      size,
    })
    .unwrap();
    Terminal::with_pty(size, pty).unwrap()
  }

  fn text(term: &mut Terminal) -> Vec<String> {
    let mut screen = Screen::new();
    term.snapshot(&mut screen);
    (0..screen.size().rows)
      .filter_map(|row| screen.visible_line(row))
      .map(|l| l.to_string().trim_end().to_string())
      .collect()
  }

  fn wait_for(term: &mut Terminal, what: &str, mut done: impl FnMut(&mut Terminal) -> bool) {
    let start = Instant::now();
    while !done(term) {
      assert!(start.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
      std::thread::sleep(Duration::from_millis(1));
    }
  }

  /// The reported bug: a program that prints a lot must finish even if nothing
  /// ever draws the terminal. This never takes a snapshot until the program
  /// has exited, so the output has to be drained by the reader thread alone.
  #[test]
  fn output_is_read_without_the_ui() {
    // Far more than a pty buffers.
    let mut term = sh("head -c 8000000 /dev/zero | tr '\\0' x; echo finished");
    wait_for(&mut term, "the program to exit", |t| t.update());

    assert!(text(&mut term).iter().any(|l| l == "finished"));
  }

  #[test]
  fn keys_are_echoed() {
    let mut term = sh("stty -echo; read line; echo \"got $line\"");
    term.perform_input('h');
    term.perform_input('i');
    term.perform_input('\r');

    wait_for(&mut term, "the echo", |t| text(t).iter().any(|l| l == "got hi"));
  }

  #[test]
  fn replies_are_sent_without_the_ui() {
    // Asks for the cursor position, and only continues once it gets an answer.
    let mut term = sh(
      "stty raw -echo; printf '\\033[6n'; dd bs=1 count=6 2>/dev/null | od -c | head -1 > /dev/null; echo answered",
    );
    wait_for(&mut term, "the program to exit", |t| t.update());

    assert!(text(&mut term).iter().any(|l| l == "answered"));
  }

  #[test]
  fn resizing_reaches_the_screen_and_the_program() {
    let mut term = sh("read line; stty size; sleep 5");
    term.set_size(Size { rows: 10, cols: 50 });

    let mut screen = Screen::new();
    wait_for(&mut term, "the new size", |t| {
      t.snapshot(&mut screen);
      screen.size() == Size { rows: 10, cols: 50 }
    });

    term.perform_input('\r');
    wait_for(&mut term, "the program to see the size", |t| text(t).iter().any(|l| l == "10 50"));
  }

  #[test]
  fn scrolling_back_shows_scrollback() {
    let mut term = sh("seq 1 100; sleep 5");
    wait_for(&mut term, "the output", |t| text(t).iter().any(|l| l == "100"));

    let mut screen = Screen::new();
    term.snapshot(&mut screen);
    assert_eq!(screen.viewport_offset(), 0);
    let live = screen.visible_line(0).unwrap().to_string();

    term.perform_mouse_scroll(0, 0, 5);
    assert_eq!(term.viewport_offset(), 5);
    wait_for(&mut term, "the scrolled screen", |t| {
      t.snapshot(&mut screen);
      screen.viewport_offset() == 5
    });
    assert_ne!(screen.visible_line(0).unwrap().to_string(), live);
  }

  #[test]
  fn snapshots_stay_quick_during_a_flood() {
    let mut term = sh("head -c 64000000 /dev/zero | tr '\\0' x; echo finished");
    let mut screen = Screen::new();

    let mut worst = Duration::ZERO;
    let mut frames = 0;
    while !term.update() {
      let start = Instant::now();
      term.snapshot(&mut screen);
      worst = worst.max(start.elapsed());
      frames += 1;
      std::thread::sleep(Duration::from_millis(1));
    }

    println!("{frames} frames, worst snapshot {worst:?}");
    assert!(frames > 0);
    // Generous, as this runs on busy machines, but a frame is never left
    // waiting for the whole flood.
    assert!(worst < Duration::from_millis(50), "snapshot took {worst:?}");
    assert!(screen.visible_line(0).is_some());
  }
}

#[test]
fn screen_capture_matches_the_state_across_scrolling() {
  let mut vt = Vt::new(4, 8);
  let mut screen = Screen::new();

  // Whatever mix of scrolling and rewriting happens between snapshots, the
  // screen has to end up showing the same text as the state.
  let steps = [
    s().print("one").crlf().print("two"),
    s().crlf().print("three").crlf().print("four").crlf().print("five"),
    s().move_to(1, 1).print("X"),
    s().crlf().crlf().print("six"),
    s().move_to(0, 0).print("Y").crlf().print("Z"),
  ];

  for step in steps {
    vt.state.begin_frame();
    vt.feed(step);
    screen.capture(&vt.state);

    let total = vt.state.scrollback_len() + vt.state.size.rows;
    for index in 0..total {
      let want = vt.state.absolute_line(index).unwrap().to_string();
      // The screen only keeps the visible rows, and one more on each side.
      if let Some(line) = screen.absolute_line(index) {
        assert_eq!(line.to_string(), want, "line {index}");
      }
    }
    for row in 0..vt.state.size.rows {
      assert!(screen.visible_line(row).is_some(), "row {row} is missing");
    }
  }
}
