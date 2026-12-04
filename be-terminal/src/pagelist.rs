#![allow(dead_code)]

//! A Ghostty-style page list: all rows of a terminal (scrollback and the
//! active screen) in one list of fixed capacity pages.
//!
//! The active screen is the last `active_rows` rows of the list, and
//! everything above it is scrollback. Scrolling the whole screen up just
//! appends a blank row at the bottom, so no row is ever moved or copied.

use std::{collections::VecDeque, ops::Range};

use crate::{
  Position, Style,
  grid::{Cell, Line, next_line_id},
};

/// The most rows in one page.
pub(crate) const PAGE_ROWS: usize = 256;

/// Per row bookkeeping. `id` and `stamp` have the same meaning as on
/// `LineRef`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RowMeta {
  /// This row soft-wraps into the next row.
  pub wrapped: bool,
  pub id:      u64,
  pub stamp:   u64,
}

/// A run of rows, stored contiguously. Every row in a page has `cols` cells.
pub(crate) struct Page {
  cols:  usize,
  cells: Vec<Cell>,
  rows:  Vec<RowMeta>,
  /// Rows before this index have been pruned. Their cells are still in
  /// `cells` until the whole page is dropped.
  head:  usize,
  /// Pages in a list have consecutive sequence numbers.
  seq:   u64,
}

/// A position tracked by the list. Stays on its row as the list is pruned,
/// scrolled and reflowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PinId(usize);

#[derive(Clone, Copy)]
struct Pin {
  seq:  u64,
  /// Row index in the page's storage (includes `head`).
  slot: usize,
  col:  usize,
}

/// A read only view of one line, with enough identity for a renderer to cache
/// what it drew.
///
/// `id` follows the line as it moves around (scrolling, insert/delete line,
/// into scrollback), and `stamp` changes whenever the cells do. So `(id,
/// stamp)` equal to a previous value means the line is byte for byte what was
/// drawn last time.
#[derive(Clone, Copy)]
pub struct LineRef<'a> {
  cells: &'a [Cell],
  meta:  &'a RowMeta,
}

pub(crate) struct PageList {
  pages:       VecDeque<Page>,
  cols:        usize,
  active_rows: usize,
  /// Rows in the whole list, including scrollback.
  total:       usize,
  limit:       usize,
  /// Stamped onto rows that get mutated.
  epoch:       u64,
  next_seq:    u64,
  /// A recycled page, to avoid reallocating.
  spare:       Option<Page>,
  pins:        Vec<Option<Pin>>,
}

fn is_blank(c: &Cell) -> bool { c.c == ' ' && c.style == Style::default() }

impl Page {
  fn new(cols: usize, seq: u64) -> Self {
    Page { cols, cells: Vec::new(), rows: Vec::new(), head: 0, seq }
  }

  fn len(&self) -> usize { self.rows.len() - self.head }
  fn is_full(&self) -> bool { self.rows.len() >= PAGE_ROWS }

  fn cells(&self, slot: usize) -> &[Cell] { &self.cells[slot * self.cols..(slot + 1) * self.cols] }

  fn parts_mut(&mut self, slot: usize) -> (&mut [Cell], &mut RowMeta) {
    let cols = self.cols;
    (&mut self.cells[slot * cols..(slot + 1) * cols], &mut self.rows[slot])
  }

  fn swap_slots(&mut self, a: usize, b: usize) {
    if a == b {
      return;
    }
    let (i, j) = (a.min(b), a.max(b));
    let cols = self.cols;
    let (l, r) = self.cells.split_at_mut(j * cols);
    l[i * cols..(i + 1) * cols].swap_with_slice(&mut r[..cols]);
    self.rows.swap(i, j);
  }

  fn reset(&mut self, cols: usize, seq: u64) {
    self.cols = cols;
    self.cells.clear();
    self.rows.clear();
    self.head = 0;
    self.seq = seq;
  }
}

impl std::ops::Deref for LineRef<'_> {
  type Target = Line;

  fn deref(&self) -> &Line { Line::from_slice(self.cells) }
}

impl<'a> LineRef<'a> {
  pub(crate) fn new(cells: &'a [Cell], meta: &'a RowMeta) -> Self { LineRef { cells, meta } }

  pub fn cells(&self) -> &'a [Cell] { self.cells }
  pub(crate) fn meta(&self) -> &'a RowMeta { self.meta }
  pub fn line(&self) -> &'a Line { Line::from_slice(self.cells) }
  /// Identifies this line across scrolling. Never reused for a different
  /// allocation of the same content.
  pub fn id(&self) -> u64 { self.meta.id }
  /// Changes whenever the cells in this line change.
  pub fn stamp(&self) -> u64 { self.meta.stamp }
  /// Whether this line soft-wraps into the next one.
  pub fn wrapped(&self) -> bool { self.meta.wrapped }
}

impl PageList {
  pub fn new(cols: usize, rows: usize) -> Self {
    let mut list = PageList {
      pages:       VecDeque::new(),
      cols:        cols.max(1),
      active_rows: rows.max(1),
      total:       0,
      limit:       crate::SCROLLBACK_LIMIT,
      epoch:       0,
      next_seq:    0,
      spare:       None,
      pins:        Vec::new(),
    };
    for _ in 0..list.active_rows {
      list.push_blank_row(Style::default());
    }
    list
  }

  // ---- Sizes ----

  pub fn cols(&self) -> usize { self.cols }
  pub fn active_rows(&self) -> usize { self.active_rows }
  #[cfg(test)]
  pub fn total_rows(&self) -> usize { self.total }
  pub fn scrollback_len(&self) -> usize { self.total - self.active_rows }

  pub fn set_scrollback_limit(&mut self, limit: usize) {
    self.limit = limit;
    self.prune();
  }

  /// Sets the stamp given to rows mutated from now on.
  pub fn set_epoch(&mut self, epoch: u64) { self.epoch = epoch; }

  // ---- Row access ----

  /// A row by absolute index. Row 0 is the oldest row in scrollback.
  pub fn row(&self, abs: usize) -> Option<LineRef<'_>> {
    if abs >= self.total {
      return None;
    }
    let (pi, slot) = self.locate(abs);
    let page = &self.pages[pi];
    Some(LineRef { cells: page.cells(slot), meta: &page.rows[slot] })
  }

  /// A row of the active screen.
  pub fn active_row(&self, row: usize) -> Option<LineRef<'_>> {
    if row >= self.active_rows {
      return None;
    }
    self.row(self.active_abs(row))
  }

  /// A row of scrollback. Row 0 is the oldest.
  pub fn scrollback_row(&self, row: usize) -> Option<LineRef<'_>> {
    if row >= self.scrollback_len() {
      return None;
    }
    self.row(row)
  }

  /// Mutable access to an active row. Stamps the row.
  pub fn line_mut(&mut self, row: usize) -> &mut Line {
    assert!(row < self.active_rows, "line out of bounds");
    let abs = self.active_abs(row);
    let epoch = self.epoch;
    let (pi, slot) = self.locate(abs);
    let (cells, meta) = self.pages[pi].parts_mut(slot);
    meta.stamp = epoch;
    Line::from_mut(cells)
  }

  pub fn put(&mut self, pos: Position, c: char, style: Style) {
    if pos.row >= self.active_rows || pos.col >= self.cols {
      return;
    }
    let abs = self.active_abs(pos.row);
    let epoch = self.epoch;
    let (pi, slot) = self.locate(abs);
    let (cells, meta) = self.pages[pi].parts_mut(slot);
    if pos.col >= cells.len() {
      return;
    }
    meta.stamp = epoch;
    cells[pos.col] = Cell { c, style };
  }

  /// Writes a run of printable ASCII. The run must fit in the row.
  pub fn put_ascii(&mut self, pos: Position, run: &[u8], style: Style) {
    let abs = self.active_abs(pos.row);
    let epoch = self.epoch;
    let (pi, slot) = self.locate(abs);
    let (cells, meta) = self.pages[pi].parts_mut(slot);
    meta.stamp = epoch;
    for (cell, &b) in cells[pos.col..pos.col + run.len()].iter_mut().zip(run) {
      *cell = Cell { c: b as char, style };
    }
  }

  /// Marks whether an active row soft-wraps into the next one. This is not a
  /// visual change, so it doesn't change the stamp.
  pub fn set_wrapped(&mut self, row: usize, wrapped: bool) {
    if row >= self.active_rows {
      return;
    }
    let abs = self.active_abs(row);
    let (pi, slot) = self.locate(abs);
    self.pages[pi].rows[slot].wrapped = wrapped;
  }

  // ---- Clearing ----

  /// Blanks a row. It keeps its id, but is no longer wrapped.
  pub fn clear_row(&mut self, row: usize, style: Style) {
    self.clear_range(row, 0..self.cols, style);
  }

  /// Blanks a range of columns in a row. Clearing through the end of the row
  /// ends any soft wrap.
  pub fn clear_range(&mut self, row: usize, cols: Range<usize>, style: Style) {
    if row >= self.active_rows {
      return;
    }
    let abs = self.active_abs(row);
    let epoch = self.epoch;
    let (pi, slot) = self.locate(abs);
    let (cells, meta) = self.pages[pi].parts_mut(slot);
    let end = cols.end.min(cells.len());
    let start = cols.start.min(end);
    cells[start..end].fill(Cell { c: ' ', style });
    meta.stamp = epoch;
    if end == cells.len() {
      meta.wrapped = false;
    }
  }

  /// Blanks the active screen.
  pub fn clear_active(&mut self, style: Style) {
    for row in 0..self.active_rows {
      self.clear_row(row, style);
    }
  }

  /// Drops all scrollback.
  pub fn erase_scrollback(&mut self) { self.prune_front(self.scrollback_len()); }

  // ---- Scrolling ----

  /// Scrolls `range` (active rows) up one row. Scrolling the whole screen
  /// appends a row at the bottom and pushes the top row into scrollback;
  /// returns 1 in that case. Any other range rotates rows in place, and
  /// returns 0.
  pub fn scroll_up(&mut self, range: Range<usize>, style: Style) -> usize {
    let range = range.start..range.end.min(self.active_rows);
    if range.is_empty() {
      return 0;
    }
    if range.start == 0 && range.end == self.active_rows {
      self.push_blank_row(style);
      self.prune();
      return 1;
    }
    self.rotate_up(range, style);
    0
  }

  /// Scrolls `range` (active rows) down one row, in place.
  pub fn scroll_down(&mut self, range: Range<usize>, style: Style) {
    let range = range.start..range.end.min(self.active_rows);
    if range.is_empty() {
      return;
    }
    self.rotate_down(range, style);
  }

  /// Inserts `count` blank rows at `row`, pushing rows down. Rows pushed past
  /// `bottom` (exclusive) are lost.
  pub fn insert_lines(&mut self, row: usize, count: usize, bottom: usize, style: Style) {
    let bottom = bottom.min(self.active_rows);
    if row >= bottom {
      return;
    }
    for _ in 0..count.min(bottom - row) {
      self.rotate_down(row..bottom, style);
    }
  }

  /// Deletes `count` rows at `row`, pulling rows up from below. New blank rows
  /// appear at `bottom` (exclusive). Never pushes into scrollback.
  pub fn delete_lines(&mut self, row: usize, count: usize, bottom: usize, style: Style) {
    let bottom = bottom.min(self.active_rows);
    if row >= bottom {
      return;
    }
    for _ in 0..count.min(bottom - row) {
      self.rotate_up(row..bottom, style);
    }
  }

  fn rotate_up(&mut self, range: Range<usize>, style: Style) {
    let base = self.active_abs(0);
    for i in range.start..range.end - 1 {
      self.swap_rows(base + i, base + i + 1);
    }
    self.reset_row(base + range.end - 1, style);
  }

  fn rotate_down(&mut self, range: Range<usize>, style: Style) {
    let base = self.active_abs(0);
    for i in (range.start + 1..range.end).rev() {
      self.swap_rows(base + i - 1, base + i);
    }
    self.reset_row(base + range.start, style);
  }

  /// Makes a row blank with a new id.
  fn reset_row(&mut self, abs: usize, style: Style) {
    let epoch = self.epoch;
    let (pi, slot) = self.locate(abs);
    let (cells, meta) = self.pages[pi].parts_mut(slot);
    cells.fill(Cell { c: ' ', style });
    *meta = RowMeta { wrapped: false, id: next_line_id(), stamp: epoch };
  }

  fn swap_rows(&mut self, a: usize, b: usize) {
    if a == b {
      return;
    }
    let (pa, sa) = self.locate(a);
    let (pb, sb) = self.locate(b);
    let pages = self.pages.make_contiguous();
    if pa == pb {
      pages[pa].swap_slots(sa, sb);
      return;
    }
    assert_eq!(pages[pa].cols, pages[pb].cols, "cannot swap rows of different widths");
    // Order so that `x` is the earlier page.
    let ((px, sx), (py, sy)) = if pa < pb { ((pa, sa), (pb, sb)) } else { ((pb, sb), (pa, sa)) };
    let (lo, hi) = pages.split_at_mut(py);
    let (x, y) = (&mut lo[px], &mut hi[0]);
    let cols = x.cols;
    x.cells[sx * cols..(sx + 1) * cols].swap_with_slice(&mut y.cells[sy * cols..(sy + 1) * cols]);
    std::mem::swap(&mut x.rows[sx], &mut y.rows[sy]);
  }

  // ---- Storage ----

  fn active_abs(&self, row: usize) -> usize { self.total - self.active_rows + row }

  /// Finds the page and storage slot of an absolute row.
  fn locate(&self, abs: usize) -> (usize, usize) {
    debug_assert!(abs < self.total);
    if abs >= self.total / 2 {
      let mut back = self.total - 1 - abs;
      for (pi, page) in self.pages.iter().enumerate().rev() {
        if back < page.len() {
          return (pi, page.head + page.len() - 1 - back);
        }
        back -= page.len();
      }
    } else {
      let mut rem = abs;
      for (pi, page) in self.pages.iter().enumerate() {
        if rem < page.len() {
          return (pi, page.head + rem);
        }
        rem -= page.len();
      }
    }
    unreachable!("row {abs} not found")
  }

  fn new_page(&mut self) -> Page {
    let seq = self.next_seq;
    self.next_seq += 1;
    match self.spare.take() {
      Some(mut page) => {
        page.reset(self.cols, seq);
        page
      }
      None => Page::new(self.cols, seq),
    }
  }

  fn ensure_back_page(&mut self) {
    if self.pages.back().is_none_or(|p| p.is_full()) {
      let page = self.new_page();
      self.pages.push_back(page);
    }
  }

  /// Appends a blank row at the bottom of the list.
  fn push_blank_row(&mut self, style: Style) {
    self.ensure_back_page();
    let (cols, epoch) = (self.cols, self.epoch);
    let page = self.pages.back_mut().unwrap();
    page.cells.extend(std::iter::repeat_n(Cell { c: ' ', style }, cols));
    page.rows.push(RowMeta { wrapped: false, id: next_line_id(), stamp: epoch });
    self.total += 1;
  }

  /// Appends a row holding `src`, padded to the width of the list.
  fn push_row_from(&mut self, src: &[Cell], wrapped: bool, id: u64) {
    self.ensure_back_page();
    let (cols, epoch) = (self.cols, self.epoch);
    let page = self.pages.back_mut().unwrap();
    page.cells.extend_from_slice(src);
    page.cells.extend(std::iter::repeat_n(Cell::default(), cols - src.len()));
    page.rows.push(RowMeta { wrapped, id, stamp: epoch });
    self.total += 1;
  }

  /// Removes the last row of the list. Pins on it move up.
  fn pop_back_row(&mut self) {
    let page = self.pages.back_mut().unwrap();
    page.rows.pop();
    page.cells.truncate(page.rows.len() * page.cols);
    self.total -= 1;
    if page.rows.len() == page.head {
      let mut page = self.pages.pop_back().unwrap();
      self.next_seq -= 1;
      page.reset(self.cols, 0);
      self.spare = Some(page);
    }
    let (seq, len) = {
      let last = self.pages.back().unwrap();
      (last.seq, last.rows.len())
    };
    for pin in self.pins.iter_mut().flatten() {
      if pin.seq > seq || (pin.seq == seq && pin.slot >= len) {
        pin.seq = seq;
        pin.slot = len - 1;
      }
    }
  }

  fn prune(&mut self) {
    if self.scrollback_len() > self.limit {
      self.prune_front(self.scrollback_len() - self.limit);
    }
  }

  /// Drops the `n` oldest rows. Never drops active rows.
  fn prune_front(&mut self, n: usize) {
    let mut n = n.min(self.scrollback_len());
    self.total -= n;
    while n > 0 {
      let front = self.pages.front_mut().unwrap();
      if n >= front.len() {
        n -= front.len();
        let mut page = self.pages.pop_front().unwrap();
        page.reset(self.cols, 0);
        self.spare = Some(page);
      } else {
        front.head += n;
        n = 0;
      }
    }
    let (seq, head) = {
      let front = self.pages.front().unwrap();
      (front.seq, front.head)
    };
    for pin in self.pins.iter_mut().flatten() {
      if pin.seq < seq || (pin.seq == seq && pin.slot < head) {
        *pin = Pin { seq, slot: head, col: 0 };
      }
    }
  }

  // ---- Pins ----

  /// Tracks a position by absolute row.
  pub fn add_pin(&mut self, abs: usize, col: usize) -> PinId {
    let pin = self.make_pin(abs.min(self.total - 1), col);
    match self.pins.iter().position(|p| p.is_none()) {
      Some(i) => {
        self.pins[i] = Some(pin);
        PinId(i)
      }
      None => {
        self.pins.push(Some(pin));
        PinId(self.pins.len() - 1)
      }
    }
  }

  /// Tracks a position on the active screen.
  pub fn add_pin_active(&mut self, row: usize, col: usize) -> PinId {
    self.add_pin(self.active_abs(row.min(self.active_rows - 1)), col)
  }

  pub fn remove_pin(&mut self, id: PinId) { self.pins[id.0] = None; }

  /// The absolute row and column of a pin.
  pub fn pin(&self, id: PinId) -> (usize, usize) {
    let pin = self.pins[id.0].expect("pin was removed");
    (self.abs_of(pin.seq, pin.slot), pin.col)
  }

  /// The active screen position of a pin, or `None` if it is in scrollback.
  pub fn pin_active(&self, id: PinId) -> Option<Position> {
    let (abs, col) = self.pin(id);
    abs.checked_sub(self.total - self.active_rows).map(|row| Position { row, col })
  }

  pub fn set_pin(&mut self, id: PinId, abs: usize, col: usize) {
    self.pins[id.0] = Some(self.make_pin(abs.min(self.total - 1), col));
  }

  pub fn set_pin_active(&mut self, id: PinId, row: usize, col: usize) {
    self.set_pin(id, self.active_abs(row.min(self.active_rows - 1)), col);
  }

  fn make_pin(&self, abs: usize, col: usize) -> Pin {
    let (pi, slot) = self.locate(abs);
    Pin { seq: self.pages[pi].seq, slot, col }
  }

  fn abs_of(&self, seq: u64, slot: usize) -> usize {
    let idx = (seq - self.pages[0].seq) as usize;
    let before: usize = self.pages.iter().take(idx).map(|p| p.len()).sum();
    before + slot - self.pages[idx].head
  }

  // ---- Resize ----

  /// Resizes the screen, reflowing soft-wrapped rows when the width changes.
  ///
  /// Pins keep pointing at the same text. `cursor` names the pin that holds
  /// the cursor, if any: when the screen gets shorter, blank rows below it are
  /// dropped before any row is pushed into scrollback, and when it gets taller
  /// rows are only pulled back from scrollback if the cursor is on the last
  /// row. Rows are never dropped, except trailing blank ones and rows past the
  /// scrollback limit.
  pub fn resize(&mut self, cols: usize, rows: usize, cursor: Option<PinId>) {
    let (cols, rows) = (cols.max(1), rows.max(1));
    if cols != self.cols {
      self.reflow(cols);
    }
    self.set_active_rows(rows, cursor);
    self.prune();
  }

  fn set_active_rows(&mut self, rows: usize, cursor: Option<PinId>) {
    let old = self.active_rows;
    while self.total < old {
      self.push_blank_row(Style::default());
    }
    let cursor_row = cursor.map(|c| self.pin(c).0);

    if rows > old {
      let grow = rows - old;
      let at_bottom = cursor_row.is_none_or(|r| r + 1 >= self.total);
      let pull = if at_bottom { grow.min(self.scrollback_len()) } else { 0 };
      for _ in 0..grow - pull {
        self.push_blank_row(Style::default());
      }
    } else if rows < old {
      let mut shrink = old - rows;
      // Never remove the cursor's row, or anything above the active screen.
      let keep = cursor_row.map_or(self.total - old, |r| r + 1).max(self.total - old);
      while shrink > 0 && self.total > keep && self.last_row_blank() {
        self.pop_back_row();
        shrink -= 1;
      }
    }
    self.active_rows = rows;
  }

  fn last_row_blank(&self) -> bool {
    let page = self.pages.back().unwrap();
    let slot = page.rows.len() - 1;
    !page.rows[slot].wrapped && page.cells(slot).iter().all(is_blank)
  }

  /// Rebuilds the whole list at a new width.
  fn reflow(&mut self, new_cols: usize) {
    let mut pins: Vec<(usize, usize, usize)> = self
      .pins
      .iter()
      .enumerate()
      .filter_map(|(i, p)| p.map(|p| (self.abs_of(p.seq, p.slot), p.col, i)))
      .collect();
    pins.sort_by_key(|p| p.0);

    let old = std::mem::take(&mut self.pages);
    self.total = 0;
    self.next_seq = 0;
    self.cols = new_cols;

    let mut logical: Vec<Cell> = Vec::new();
    let mut pending: Vec<(usize, usize)> = Vec::new();
    let mut moved: Vec<(usize, usize, usize)> = Vec::new();
    let mut segs: Vec<usize> = Vec::new();
    let mut first_id: Option<u64> = None;
    let mut next_pin = 0;
    let mut abs = 0;

    for page in &old {
      for slot in page.head..page.rows.len() {
        let meta = page.rows[slot];
        first_id.get_or_insert(meta.id);
        let base = logical.len();
        logical.extend_from_slice(page.cells(slot));
        while next_pin < pins.len() && pins[next_pin].0 == abs {
          pending.push((pins[next_pin].2, base + pins[next_pin].1));
          next_pin += 1;
        }
        if !meta.wrapped {
          self.emit_logical(&mut logical, first_id.take(), &mut pending, &mut moved, &mut segs);
        }
        abs += 1;
      }
    }
    if first_id.is_some() {
      self.emit_logical(&mut logical, first_id.take(), &mut pending, &mut moved, &mut segs);
    }
    if self.total == 0 {
      self.push_blank_row(Style::default());
    }

    for (pin, abs, col) in moved {
      self.pins[pin] = Some(self.make_pin(abs, col));
    }
  }

  /// Writes one logical line (a run of soft-wrapped rows) into the list, broken
  /// at the current width. Records where the pins in `pending` (index, offset
  /// in the line) ended up in `moved`.
  fn emit_logical(
    &mut self,
    logical: &mut Vec<Cell>,
    first_id: Option<u64>,
    pending: &mut Vec<(usize, usize)>,
    moved: &mut Vec<(usize, usize, usize)>,
    segs: &mut Vec<usize>,
  ) {
    while logical.last().is_some_and(is_blank) {
      logical.pop();
    }
    let new_cols = self.cols;
    let len = logical.len();
    let start_row = self.total;
    let mut id = first_id;
    segs.clear();

    if len == 0 {
      segs.push(0);
      self.push_row_from(&[], false, id.take().unwrap_or_else(next_line_id));
    } else {
      let mut start = 0;
      while start < len {
        let mut end = (start + new_cols).min(len);
        if end < len {
          // Don't split a wide char from its spacer cell.
          while end > start + 1 && logical[end].c == '\0' {
            end -= 1;
          }
        }
        segs.push(start);
        self.push_row_from(&logical[start..end], end < len, id.take().unwrap_or_else(next_line_id));
        start = end;
      }
    }

    for (pin, offset) in pending.drain(..) {
      let k = segs.iter().rposition(|&s| s <= offset).unwrap_or(0);
      let col = (offset - segs[k]).min(new_cols - 1);
      moved.push((pin, start_row + k, col));
    }
    logical.clear();
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn pl(cols: usize, rows: usize) -> PageList { PageList::new(cols, rows) }

  fn text(l: &PageList, abs: usize) -> String {
    l.row(abs).unwrap().line().to_string().trim_end().to_string()
  }

  fn all_text(l: &PageList) -> Vec<String> { (0..l.total_rows()).map(|i| text(l, i)).collect() }

  fn active_text(l: &PageList) -> Vec<String> {
    (0..l.active_rows()).map(|i| text(l, l.total_rows() - l.active_rows() + i)).collect()
  }

  /// Writes `s` starting at the start of active row `row`, soft-wrapping.
  fn write(l: &mut PageList, row: usize, s: &str) -> usize {
    let (mut r, mut c) = (row, 0);
    for ch in s.chars() {
      if c == l.cols() {
        l.set_wrapped(r, true);
        r += 1;
        c = 0;
      }
      l.put(Position { row: r, col: c }, ch, Style::default());
      c += 1;
    }
    r
  }

  fn pos(row: usize, col: usize) -> Position { Position { row, col } }

  #[test]
  fn append_scroll_prune() {
    let mut l = pl(4, 3);
    l.set_scrollback_limit(300);
    for i in 0..1000 {
      write(&mut l, 2, &format!("{i}"));
      assert_eq!(l.scroll_up(0..3, Style::default()), 1);
    }
    assert_eq!(l.scrollback_len(), 300);
    assert_eq!(l.total_rows(), 303);
    // The oldest kept row is number 698 (two blank rows came first).
    assert_eq!(text(&l, 0), "698");
    assert_eq!(text(&l, 299), "997");
    assert_eq!(text(&l, 300), "998");
    assert!(l.pages.len() <= 3);
    l.erase_scrollback();
    assert_eq!(l.scrollback_len(), 0);
    assert_eq!(l.total_rows(), 3);
  }

  #[test]
  fn full_scroll_moves_nothing() {
    let mut l = pl(4, 3);
    write(&mut l, 0, "a");
    let id = l.active_row(0).unwrap().id();
    l.scroll_up(0..3, Style::default());
    assert_eq!(l.scrollback_row(0).unwrap().id(), id);
    assert_eq!(text(&l, 0), "a");
    assert_eq!(active_text(&l), ["", "", ""]);
  }

  #[test]
  fn scroll_regions() {
    let mut l = pl(4, 5);
    for (i, s) in ["a", "b", "c", "d", "e"].iter().enumerate() {
      write(&mut l, i, s);
    }
    let id_c = l.active_row(2).unwrap().id();
    assert_eq!(l.scroll_up(1..4, Style::default()), 0);
    assert_eq!(active_text(&l), ["a", "c", "d", "", "e"]);
    assert_eq!(l.scrollback_len(), 0);
    assert_eq!(l.active_row(1).unwrap().id(), id_c);
    l.scroll_down(1..4, Style::default());
    assert_eq!(active_text(&l), ["a", "", "c", "d", "e"]);
    l.insert_lines(2, 2, 5, Style::default());
    assert_eq!(active_text(&l), ["a", "", "", "", "c"]);
    l.delete_lines(0, 2, 5, Style::default());
    assert_eq!(active_text(&l), ["", "", "c", "", ""]);
    // delete_lines on the whole screen never pushes.
    l.delete_lines(0, 1, 5, Style::default());
    assert_eq!(l.scrollback_len(), 0);
  }

  #[test]
  fn scroll_region_across_pages() {
    let mut l = pl(3, 4);
    // Fill most of a page so the active area straddles two pages.
    for _ in 0..(PAGE_ROWS - 2) {
      l.scroll_up(0..4, Style::default());
    }
    assert!(l.pages.len() >= 2);
    for (i, s) in ["a", "b", "c", "d"].iter().enumerate() {
      write(&mut l, i, s);
    }
    l.scroll_up(0..3, Style::default());
    assert_eq!(active_text(&l), ["b", "c", "", "d"]);
    l.scroll_down(0..4, Style::default());
    assert_eq!(active_text(&l), ["", "b", "c", ""]);
  }

  #[test]
  fn pins_survive_prune_and_scroll() {
    let mut l = pl(4, 3);
    l.set_scrollback_limit(5);
    write(&mut l, 1, "xy");
    let pin = l.add_pin_active(1, 1);
    assert_eq!(l.pin_active(pin), Some(pos(1, 1)));
    l.scroll_up(0..3, Style::default());
    // The pin stays on its text, which is now one row up.
    assert_eq!(l.pin_active(pin), Some(pos(0, 1)));
    l.scroll_up(0..3, Style::default());
    assert_eq!(l.pin_active(pin), None);
    let (abs, col) = l.pin(pin);
    assert_eq!(text(&l, abs), "xy");
    assert_eq!(col, 1);
    for _ in 0..10 {
      l.scroll_up(0..3, Style::default());
    }
    // Pruned: clamps to the oldest row.
    assert_eq!(l.pin(pin), (0, 0));
    l.set_pin_active(pin, 2, 3);
    assert_eq!(l.pin_active(pin), Some(pos(2, 3)));
    l.remove_pin(pin);
  }

  #[test]
  fn reflow_round_trip() {
    let mut l = pl(10, 4);
    write(&mut l, 0, "abcdefghijklmnopqrst12");
    assert_eq!(active_text(&l), ["abcdefghij", "klmnopqrst", "12", ""]);
    l.resize(5, 4, None);
    assert_eq!(l.cols(), 5);
    assert_eq!(all_text(&l)[..5], ["abcde", "fghij", "klmno", "pqrst", "12"]);
    assert!(l.row(0).unwrap().wrapped());
    assert!(!l.row(4).unwrap().wrapped());
    l.resize(10, 4, None);
    let t = all_text(&l);
    assert_eq!(t[..3], ["abcdefghij", "klmnopqrst", "12"]);
    l.resize(30, 4, None);
    assert_eq!(text(&l, l.total_rows() - 4), "abcdefghijklmnopqrst12");
  }

  #[test]
  fn hard_newlines_not_joined() {
    let mut l = pl(6, 4);
    write(&mut l, 0, "abc");
    write(&mut l, 1, "def");
    l.resize(12, 4, None);
    assert_eq!(active_text(&l), ["abc", "def", "", ""]);
    l.resize(2, 4, None);
    let t = all_text(&l);
    assert_eq!(t[..4], ["ab", "c", "de", "f"]);
    assert!(l.row(0).unwrap().wrapped());
    assert!(!l.row(1).unwrap().wrapped());
  }

  #[test]
  fn cursor_pin_same_text() {
    let mut l = pl(10, 4);
    write(&mut l, 1, "hello world, friends");
    // Cursor on the 'w' of "world".
    let cur = l.add_pin_active(2, 0);
    l.set_pin_active(cur, 1, 6);
    for (cols, rows) in [(4, 4), (7, 6), (3, 3), (20, 5), (10, 4)] {
      l.resize(cols, rows, Some(cur));
      let (abs, col) = l.pin(cur);
      assert_eq!(l.row(abs).unwrap().cells()[col].c, 'w', "cols {cols} rows {rows}");
    }
  }

  #[test]
  fn shrink_rows_pushes_to_scrollback() {
    let mut l = pl(4, 5);
    for (i, s) in ["a", "b", "c", "d", "e"].iter().enumerate() {
      write(&mut l, i, s);
    }
    let cur = l.add_pin_active(4, 0);
    l.resize(4, 3, Some(cur));
    assert_eq!(l.scrollback_len(), 2);
    assert_eq!(all_text(&l), ["a", "b", "c", "d", "e"]);
    assert_eq!(l.pin_active(cur), Some(pos(2, 0)));
  }

  #[test]
  fn shrink_rows_drops_blank_rows_below_cursor() {
    let mut l = pl(4, 6);
    write(&mut l, 0, "a");
    write(&mut l, 1, "b");
    let cur = l.add_pin_active(1, 0);
    l.resize(4, 3, Some(cur));
    assert_eq!(l.scrollback_len(), 0);
    assert_eq!(active_text(&l), ["a", "b", ""]);
    assert_eq!(l.pin_active(cur), Some(pos(1, 0)));
  }

  #[test]
  fn grow_rows_pulls_back() {
    let mut l = pl(4, 3);
    for i in 0..3 {
      write(&mut l, 2, &format!("{i}"));
      l.scroll_up(0..3, Style::default());
    }
    write(&mut l, 0, "x");
    write(&mut l, 1, "y");
    write(&mut l, 2, "z");
    assert_eq!(l.scrollback_len(), 3);
    let cur = l.add_pin_active(2, 0);
    l.resize(4, 5, Some(cur));
    assert_eq!(l.scrollback_len(), 1);
    assert_eq!(active_text(&l), ["", "0", "x", "y", "z"]);
    assert_eq!(l.pin_active(cur), Some(pos(4, 0)));
    // More than the scrollback has: the rest is blank, below.
    l.resize(4, 9, Some(cur));
    assert_eq!(l.scrollback_len(), 0);
    assert_eq!(l.total_rows(), 9);
    assert_eq!(text(&l, 2), "0");
  }

  #[test]
  fn grow_rows_cursor_in_middle_adds_blank_rows() {
    let mut l = pl(4, 3);
    l.scroll_up(0..3, Style::default());
    write(&mut l, 0, "a");
    let cur = l.add_pin_active(0, 0);
    l.resize(4, 5, Some(cur));
    assert_eq!(l.scrollback_len(), 1);
    assert_eq!(active_text(&l), ["a", "", "", "", ""]);
    assert_eq!(l.pin_active(cur), Some(pos(0, 0)));
  }

  #[test]
  fn reflow_with_scrollback_and_prune() {
    let mut l = pl(8, 2);
    l.set_scrollback_limit(4);
    for _ in 0..6 {
      write(&mut l, 1, "abcdefgh");
      l.scroll_up(0..2, Style::default());
    }
    // Narrowing doubles every row, so scrollback is pruned to the limit.
    l.resize(4, 2, None);
    assert_eq!(l.scrollback_len(), 4);
  }

  #[test]
  fn id_and_stamp() {
    let mut l = pl(6, 3);
    l.set_epoch(1);
    write(&mut l, 0, "abcdefghij");
    let id0 = l.active_row(0).unwrap().id();
    let (id1, id2) = (l.active_row(1).unwrap().id(), l.active_row(2).unwrap().id());
    assert!(id0 != id1 && id1 != id2);
    assert_eq!(l.active_row(0).unwrap().stamp(), 1);
    assert_eq!(l.active_row(2).unwrap().stamp(), 0);

    l.set_epoch(2);
    l.put(pos(2, 0), 'q', Style::default());
    assert_eq!(l.active_row(2).unwrap().stamp(), 2);
    assert_eq!(l.active_row(0).unwrap().stamp(), 1);
    // Wrapping alone is not a visual change.
    l.set_wrapped(1, true);
    assert_eq!(l.active_row(1).unwrap().stamp(), 1);

    // Rows keep id and stamp as they move.
    l.scroll_up(0..3, Style::default());
    assert_eq!(l.scrollback_row(0).unwrap().id(), id0);
    assert_eq!(l.scrollback_row(0).unwrap().stamp(), 1);
    assert_eq!(l.active_row(1).unwrap().id(), id2);
    // The new row is fresh.
    let fresh = l.active_row(2).unwrap().id();
    assert!(fresh != id0 && fresh != id1 && fresh != id2);

    // A reflowed logical line keeps the id of its first row, with a new stamp.
    l.set_epoch(3);
    l.resize(3, 3, None);
    let first = (0..l.total_rows()).find(|&i| text(&l, i) == "abc").unwrap();
    assert_eq!(l.row(first).unwrap().id(), id0);
    assert_eq!(l.row(first).unwrap().stamp(), 3);
    let ids: Vec<u64> = (0..l.total_rows()).map(|i| l.row(i).unwrap().id()).collect();
    let mut dedup = ids.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(dedup.len(), ids.len());
  }

  #[test]
  fn wide_chars_not_split() {
    let mut l = pl(6, 3);
    // "ab" then a wide char (lead + spacer) then "cd".
    for (i, c) in ['a', 'b', '\u{4e2d}', '\0', 'c', 'd'].iter().enumerate() {
      l.put(pos(0, i), *c, Style::default());
    }
    l.resize(3, 3, None);
    // The wide char would straddle the wrap, so it moves to the next row.
    let t = all_text(&l);
    assert_eq!(t[0], "ab");
    assert_eq!(t[1], "\u{4e2d}c");
    assert_eq!(t[2], "d");
    assert!(l.row(0).unwrap().wrapped());
    assert_eq!(l.row(1).unwrap().cells()[1].c, '\0');
  }
}
