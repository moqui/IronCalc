//! Evaluation of every formula in the workbook.
//!
//! The algorithm in short:
//!
//! * A **pass** is the plain top-down recursion: to evaluate a cell, evaluate
//!   the cells it reads as it meets them. A cell met while it is already being
//!   evaluated closes a cycle. Dynamic array anchors are evaluated first, in a
//!   remembered order, then every formula of every sheet.
//! * A dynamic array writes cells other than its own, and which ones is only
//!   known once it has run. Anything that read one of those positions earlier
//!   in the pass read the wrong thing. So the pass records what formulas saw
//!   at the positions they read, and when an anchor is about to contradict a
//!   record, the pass is **abandoned and started again with that anchor
//!   before the cells that read it**. Each restart is a fact learned about
//!   the sheet, "this anchor runs before that reader"; the driver keeps the
//!   facts and orders the anchors by them. A restart can only happen when
//!   the order breaks a fact not yet known, so there are at most `n²` of
//!   them, and a loop of anchors reading each other's areas shows up as a
//!   cycle among the facts. An anchor whose own inputs read its area is
//!   contradicted by itself wherever it sits: it is circular.
//! * Spill cells left by a previous evaluation are never read as values
//!   before their anchor has run in the current pass; they still block other
//!   arrays, which is how the array that spilled first keeps its cells. The
//!   one thing they cannot do is stand in for the anchor's output: when an
//!   anchor gives them up and only its own inputs were blocked by them, they
//!   were history, not a dependency. They are dropped for the rest of the
//!   evaluation and the pass starts again without them.
//!
//! * The recursion is bounded, in formulas and in stack. When it would go
//!   deeper it **unwinds**: the formulas in progress end without storing
//!   anything but stay on the stack, still `Evaluating`. The outermost one
//!   then **replays** the stack from the top, the deepest cell first, as often
//!   as it takes. A long chain of formulas therefore costs memory and about
//!   one extra run per cell instead of overflowing the stack of the thread.
//!
//! The order of the anchors survives across evaluations, so a sheet that
//! needed restarts once evaluates in a single pass afterwards.
//!
//! Nothing here depends on the order in which cells are visited, only the
//! amount of work does.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use crate::calc_result::CalcResult;
use crate::constants::{LAST_COLUMN, LAST_ROW};
use crate::dependencies::Rect;
use crate::expressions::parser::Node;
use crate::expressions::token::Error;
use crate::expressions::types::Area;
use crate::expressions::types::CellReferenceIndex;
use crate::functions::math_and_trigonometry::array_size::{check_size, size, MAX_HELD, NODE};
use crate::model::Model;
use crate::names::ParsedDefinedName;
use crate::sheet_data::Changes;
use crate::stack::{address, used_apart, APART};
use crate::types::{ArrayKind, Cell, FormulaValue, Worksheet};

/// The hasher of the maps the evaluation keeps about positions. Their keys are
/// three small integers and every formula looks several of them up, which
/// made the default hasher, built to resist chosen keys, a fifth of the cost
/// of an evaluation. This one multiplies and rotates, a word at a time.
#[derive(Default, Clone, Copy)]
pub(crate) struct KeyHasher(u64);

impl std::hash::Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u32(*byte as u32);
        }
    }

    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ i as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_i32(&mut self, i: i32) {
        self.write_u32(i as u32);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

pub(crate) type KeyBuild = std::hash::BuildHasherDefault<KeyHasher>;

/// `(sheet, row, column)`: a position in the workbook.
pub(crate) type CellKey = (u32, i32, i32);

fn key(cell: CellReferenceIndex) -> CellKey {
    (cell.sheet, cell.row, cell.column)
}

/// What the evaluation needs to know about a formula cell in order to run it
/// and to store its result: everything but its value. A few numbers, copied
/// out of the cell, so that the sheet is not borrowed while the formula runs
/// and the cell does not have to be cloned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct FormulaCell {
    /// Index of the formula in the parsed formulas of the sheet.
    pub(crate) f: i32,
    /// Style index.
    pub(crate) s: i32,
    /// For the anchor of an array: whether it is dynamic, and the area
    /// `(width, height)` it occupies now.
    pub(crate) array: Option<(bool, (i32, i32))>,
}

impl FormulaCell {
    /// `None` if the cell does not hold a formula.
    pub(crate) fn of(cell: &Cell) -> Option<FormulaCell> {
        match cell {
            Cell::CellFormula { f, s, .. } => Some(FormulaCell {
                f: *f,
                s: *s,
                array: None,
            }),
            Cell::ArrayFormula { f, s, r, kind, .. } => Some(FormulaCell {
                f: *f,
                s: *s,
                array: Some((matches!(kind, ArrayKind::Dynamic), *r)),
            }),
            _ => None,
        }
    }
}

/// The state of a formula cell within the current pass. Absent means it has
/// not been evaluated yet.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CellState {
    Evaluating,
    Evaluated,
}

/// What a formula found at a position when it read it, as far as spills are
/// concerned. A spill written into a position seen `Empty`, or a spill cell
/// removed from a position seen `Occupied`, contradicts the reader.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Seen {
    Empty,
    Occupied,
}

/// What was seen at one position in the current pass: the root of the
/// recursion that first read it as empty, and the root of the recursion on
/// whose behalf an array was first blocked by it. Both can be set for the
/// same position: a leftover spill cell of the anchor being evaluated is read
/// as empty on its behalf, and then blocks an array evaluated on demand
/// inside it. Keeping only the first record would let the anchor remove the
/// cell without contradicting the blocked array.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct SeenRecord {
    pub(crate) empty: Option<CellReferenceIndex>,
    pub(crate) occupied: Option<CellReferenceIndex>,
}

/// A rectangle read as empty on behalf of `root`, in one go. A function that
/// walks a whole column or row visits only the sheet's used area; the rest of
/// the range holds nothing, and the formula depends on it all the same. That
/// remainder is one record, not one per cell, so a whole-column read costs a
/// single entry beyond the cells it visits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct SeenRange {
    pub(crate) root: CellReferenceIndex,
    pub(crate) sheet: u32,
    pub(crate) row1: i32,
    pub(crate) column1: i32,
    pub(crate) row2: i32,
    pub(crate) column2: i32,
}

impl SeenRange {
    fn area(&self) -> Rect {
        Rect {
            sheet: self.sheet,
            row1: self.row1,
            column1: self.column1,
            row2: self.row2,
            column2: self.column2,
        }
    }
}

/// Why the current pass is abandoned. In every case the pass starts again,
/// after the driver has learned what the restart says about the order.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Restart {
    /// A spill cell of this anchor was read, on behalf of `reader`, before the
    /// anchor had run. The word "stale" means is a leftover from a previous evaluation.
    /// Example:
    /// A1 = SEQUENCE(1,1,5)
    /// B1 = SEQUENCE(3)
    /// The evaluation order in A1, B1, no restarts
    /// Then we switch A1 = SEQUENCE(1,1,B3)
    /// Then A1 reads B3 which is a leftover from the previous evaluation of B1.
    StaleRead {
        anchor: CellReferenceIndex,
        reader: CellReferenceIndex,
    },
    /// What this anchor is about to write contradicts something read on behalf
    /// of `readers`, other cells: the anchor should have run before them.
    /// The same two formulas on a fresh sheet, with nothing spilled yet:
    /// A1 = SEQUENCE(1,1,B3)
    /// B1 = SEQUENCE(3)
    /// While evaluating natural order A1 reads B3 and takes note of that. When B1 evaluates it wants to write
    /// B3 and finds a conflict
    Conflict {
        anchor: CellReferenceIndex,
        readers: Vec<CellReferenceIndex>,
    },
    /// What this anchor is about to write contradicts only reads made on its
    /// own behalf: its inputs depend on its own output. It is circular.
    SelfContradiction(CellReferenceIndex),
    /// The spill cells this anchor is giving up, left by a previous
    /// evaluation, blocked an array evaluated on its own behalf and nothing
    /// else. The anchor's inputs depended on its history, not on its output:
    /// the cells are dropped for the rest of the evaluation.
    /// An example will be:
    ///   A1 = 1
    ///   B2 = IF(A1=1, SEQUENCE(2,2), IF(ISERROR(C1), 5, 7))
    ///   C1 = SEQUENCE(3)
    /// The evaluation order in A1, B2, C1, no restarts. C1 is #SPILL!
    /// Now we set A1 = 0. A2 will read C1 and force it's evaluation that will still be blocked by the stale spill from the previous C1 evaluation.
    /// The evaluation of B2 will want to delete C2 and C3 which are the stale cells.
    StaleCells(CellReferenceIndex, Vec<CellKey>),
}

impl Restart {
    fn anchor(&self) -> CellReferenceIndex {
        match self {
            Restart::StaleRead { anchor, .. }
            | Restart::Conflict { anchor, .. }
            | Restart::SelfContradiction(anchor)
            | Restart::StaleCells(anchor, _) => *anchor,
        }
    }
}

/// The driver's memory of one evaluation: the facts learned about the order,
/// and the anchors marked circular.
///
/// Every pass starts from the same sheet, so a pass is a function of the
/// anchor order and of the circular set. A restart says that some readers
/// read an anchor's area before it ran: a fact, "the anchor runs before each
/// of them", that the current order breaks. The driver records the fact and
/// repairs the order so that every fact holds, moving the anchor and what
/// must precede it to just before the reader (`learn`). Since the order
/// always respects the known facts, every restart adds a fact that was not
/// known; there are at most `n(n-1)` of them. When a fact would close a
/// cycle, the anchors on the cycle read each other's areas and no order can
/// serve them: they are marked circular, at most `n` times.
/// A marked anchor runs no formula and, its stale cells dropped, writes and
/// blocks nothing, so it never restarts again. Stale-cell restarts drop at
/// least one cell each. Hence the loop ends, with no cap needed.
struct RestartLog {
    /// Anchors marked circular so far; passed to every pass.
    circular: Vec<CellKey>,
    /// `(a, r)`: `a` runs before `r`. Learned from restarts; never broken by
    /// the order; acyclic.
    facts: Vec<(CellReferenceIndex, CellReferenceIndex)>,
    /// Every restart of this evaluation.
    restarts: u32,
}

impl RestartLog {
    fn new() -> Self {
        RestartLog {
            circular: Vec::new(),
            facts: Vec::new(),
            restarts: 0,
        }
    }

    /// Records a restart: learns its facts, marks what it proves circular and
    /// reorders `order` to respect the facts. Returns the anchors newly
    /// marked circular.
    fn record(
        &mut self,
        restart: &Restart,
        order: &mut Vec<CellReferenceIndex>,
    ) -> Vec<CellReferenceIndex> {
        self.restarts += 1;
        let anchor = restart.anchor();
        let readers: Vec<CellReferenceIndex> = match restart {
            Restart::StaleRead { reader, .. } => vec![*reader],
            Restart::Conflict { readers, .. } => readers.clone(),
            Restart::SelfContradiction(_) => vec![],
            Restart::StaleCells(..) => return Vec::new(),
        };
        let mut newly_circular: Vec<CellReferenceIndex> = Vec::new();
        if let Restart::SelfContradiction(_) = restart {
            self.mark(anchor, &mut newly_circular);
        }
        for reader in readers {
            if self.circular.contains(&key(anchor)) {
                break;
            }
            if self.circular.contains(&key(reader)) {
                // Marked while an earlier reader was learned: on a loop,
                // nothing to order it against.
                continue;
            }
            self.learn(anchor, reader, order, &mut newly_circular);
        }
        newly_circular
    }

    /// Learns that `anchor` runs before `reader`, one restart's fact. If the
    /// facts already place `reader` before `anchor`, the two are on a loop of
    /// anchors reading each other's areas, with everything the facts place
    /// between them: all of it is marked. Otherwise the fact is kept and the
    /// order repaired: `anchor`, and whatever the facts place before it, move
    /// from behind `reader` to just before it, in their present order.
    fn learn(
        &mut self,
        anchor: CellReferenceIndex,
        reader: CellReferenceIndex,
        order: &mut Vec<CellReferenceIndex>,
        newly_circular: &mut Vec<CellReferenceIndex>,
    ) {
        if reader == anchor {
            return;
        }
        let before_anchor = self.reachable(anchor, |a, r| (r, a));
        if before_anchor.contains(&reader) {
            let after_reader = self.reachable(reader, |a, r| (a, r));
            for cell in before_anchor {
                if after_reader.contains(&cell) {
                    self.mark(cell, newly_circular);
                }
            }
            return;
        }
        self.facts.push((anchor, reader));
        let Some(reader_position) = order.iter().position(|c| *c == reader) else {
            return;
        };
        let moved: Vec<CellReferenceIndex> = order[reader_position + 1..]
            .iter()
            .copied()
            .filter(|cell| before_anchor.contains(cell))
            .collect();
        order.retain(|cell| !moved.contains(cell));
        order.splice(reader_position..reader_position, moved);
    }

    /// Marks an anchor circular. A marked anchor neither writes nor reads:
    /// its facts are spent.
    fn mark(&mut self, cell: CellReferenceIndex, newly_circular: &mut Vec<CellReferenceIndex>) {
        if self.circular.contains(&key(cell)) {
            return;
        }
        self.circular.push(key(cell));
        newly_circular.push(cell);
        self.facts.retain(|(a, r)| *a != cell && *r != cell);
    }

    /// Everything reachable from `start` along the facts, `start` included,
    /// with `edge` giving the direction to follow.
    fn reachable(
        &self,
        start: CellReferenceIndex,
        edge: fn(
            CellReferenceIndex,
            CellReferenceIndex,
        ) -> (CellReferenceIndex, CellReferenceIndex),
    ) -> Vec<CellReferenceIndex> {
        let mut seen = vec![start];
        let mut todo = vec![start];
        while let Some(cell) = todo.pop() {
            for (a, r) in &self.facts {
                let (from, to) = edge(*a, *r);
                if from == cell && !seen.contains(&to) {
                    seen.push(to);
                    todo.push(to);
                }
            }
        }
        seen
    }
}

/// Everything the evaluation needs besides the workbook itself.
pub(crate) struct Evaluation {
    /// The dynamic anchors, in the order in which they are evaluated. Kept
    /// across evaluations: the order the restarts arrived at stays, so the
    /// next evaluation needs no restart. New anchors are appended in natural
    /// `(sheet, row, column)` order.
    pub(crate) anchor_order: Vec<CellReferenceIndex>,
    /// Formula cells touched in the current pass, and their state.
    pub(crate) cells: HashMap<CellKey, CellState, KeyBuild>,
    /// Cells being evaluated, innermost last.
    pub(crate) stack: Vec<CellReferenceIndex>,
    /// The cell the driver is evaluating: the root of the current recursion,
    /// on whose behalf every read of the pass is recorded.
    pub(crate) root: Option<CellReferenceIndex>,
    /// Cells known to be circular. Marked on the stack when a read closes a
    /// loop, or by the driver when an anchor's spill contradicts its own inputs;
    /// the latter survive restarts within one evaluation.
    pub(crate) circular: HashSet<CellKey, KeyBuild>,
    /// What formulas saw at the positions they read in the current pass, and
    /// the root of the recursion the read was made in (the cell the driver was
    /// evaluating at the time), one record per kind.
    pub(crate) seen: HashMap<CellKey, SeenRecord, KeyBuild>,
    /// Rectangles read as empty in one go, with their root (`SeenRange`), each
    /// once for a root.
    pub(crate) seen_ranges: Vec<SeenRange>,
    /// Those of the last root in `seen_ranges`.
    root_ranges: HashSet<Rect, KeyBuild>,
    /// Set when the current pass must be abandoned. Every evaluation in
    /// progress then returns without storing anything.
    pub(crate) restart: Option<Restart>,
    /// True while `evaluate()` is running a pass. Outside a pass (conditional
    /// formatting at load time, formula helpers) there is no driver to restart
    /// anything, so cells are simply evaluated on demand.
    pub(crate) in_pass: bool,
    /// Whether the reads of the current pass are put on record (`seen`,
    /// `seen_ranges`). They are recorded for an anchor's spill to be checked
    /// against, so a pass with no dynamic anchor records none.
    pub(crate) record_reads: bool,
    /// Number of restarts the last `evaluate()` needed. For tests and tuning.
    pub(crate) restarts_in_last_evaluation: u32,
    /// Formulas run since the evaluation began, replays and restarts
    /// included.
    pub(crate) formulas_run: usize,
    /// Number of formulas running right now, that is the depth of the
    /// recursion. It can be smaller than `stack.len()`: see `unwinding`.
    pub(crate) depth: usize,
    /// The deepest the recursion is allowed to go, in formulas.
    pub(crate) max_depth: usize,
    /// The most stack the recursion is allowed to use, in bytes, measured from
    /// the outermost formula. How much one formula needs varies a lot, with
    /// the formula and with the build, so a number of formulas alone does not
    /// bound the stack.
    pub(crate) max_stack: usize,
    /// Where the stack was when the outermost formula started.
    pub(crate) stack_base: usize,
    /// Set when the recursion got too deep. Like a pending restart, every
    /// evaluation in progress then returns without storing anything; unlike a
    /// restart, the cells stay on `stack`, still `Evaluating`, to be run again
    /// from the top once the recursion has unwound.
    pub(crate) unwinding: bool,
    /// Why the formula that runs is an error, whatever comes of it: it asked
    /// for a range that is too large (`Model::unread`), or for more arrays at
    /// once than there is memory for (`Evaluation::hold`).
    pub(crate) refused: Option<(Error, String)>,
    /// The bytes of the arrays that the formulas running now hold: the ones
    /// a formula has made so far and still needs, and those of the formulas
    /// that wait for it. `Model::evaluate_node_or_union` lets go of what a
    /// node held when the node is done, but for its result.
    pub(crate) held: usize,
    /// The bytes of the cells that arrays have been spilled into in this pass.
    spilled: usize,
    /// The most of both together (`Model::set_evaluation_memory_limit`).
    memory_limit: usize,
    /// How deep the lambdas of the formula that runs have called one another.
    pub(crate) lambda_depth: usize,
    /// How long an evaluation may take (`Model::set_evaluation_time_limit`):
    /// past it, what is not done is an error, "not calculated in time".
    time_limit: Option<std::time::Duration>,
    /// When the evaluation that runs now ends, by `time_limit`.
    deadline: Option<std::time::Instant>,
    /// Set while an evaluation runs. One that finds it set comes after an
    /// evaluation that did not end, but panicked.
    running: bool,
    /// The nodes evaluated and the cells and rows read since the clock was
    /// last looked at.
    work: u32,
    /// Set when the evaluation that runs now is past its deadline.
    pub(crate) ran_out: bool,
    /// The formulas that hold the error of an evaluation out of time. An
    /// evaluation of the changes runs one of them again only when its formula
    /// or what it read is written, and a volatile one is not run again for
    /// being volatile. A full evaluation runs them all again.
    pub(crate) late: HashSet<CellKey, KeyBuild>,
}

/// The nodes evaluated and the cells and rows read between two looks at the
/// clock: an evaluation with no time limit never looks.
const WORK_PER_LOOK: u32 = 1024;

/// The multiplications of a matrix function that count as one cell read.
const PRODUCTS_PER_WORK: usize = 64;

/// The cells of a range that count as one node evaluated.
const CELLS_PER_WORK: usize = 16;

/// What a formula holds that its evaluation had no time for.
pub(crate) const NOT_IN_TIME: &str = "Not calculated in time";

/// How deep the recursion may go when nobody has said otherwise, in formulas
/// and in bytes of stack. Measured on a chain of `=A2+1`: a formula takes about
/// 3 KB of stack in a release build and 16 KB in a debug build, and three to
/// four times that when it nests a few functions. The limits are far below
/// what the smallest common stacks hold (1 MB in WebAssembly, 2 MB for a
/// thread) and cost nothing to workbooks that never reach them.
const DEFAULT_MAX_DEPTH: usize = 64;
const DEFAULT_MAX_STACK: usize = 256 * 1024;

/// The limit a new model starts with. Under test it can be set from outside,
/// `IRONCALC_MAX_DEPTH=1 cargo test`, so that every test of the crate runs
/// through the unwind and the replay.
fn default_max_depth() -> usize {
    #[cfg(test)]
    if let Some(max_depth) = std::env::var("IRONCALC_MAX_DEPTH")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return max_depth;
    }
    DEFAULT_MAX_DEPTH
}

impl Default for Evaluation {
    fn default() -> Self {
        Evaluation {
            anchor_order: Vec::new(),
            cells: HashMap::default(),
            stack: Vec::new(),
            root: None,
            circular: HashSet::default(),
            seen: HashMap::default(),
            seen_ranges: Vec::new(),
            root_ranges: HashSet::default(),
            restart: None,
            in_pass: false,
            record_reads: false,
            restarts_in_last_evaluation: 0,
            formulas_run: 0,
            depth: 0,
            max_depth: default_max_depth(),
            max_stack: DEFAULT_MAX_STACK,
            stack_base: 0,
            unwinding: false,
            refused: None,
            held: 0,
            spilled: 0,
            memory_limit: MAX_HELD,
            lambda_depth: 0,
            time_limit: None,
            deadline: None,
            running: false,
            work: 0,
            ran_out: false,
            late: HashSet::default(),
        }
    }
}

impl Evaluation {
    /// Gives what runs from here on the whole time limit: an evaluation, and after it the conditional formats, which
    /// read the values as they came.
    pub(crate) fn wind_clock(&mut self) {
        self.ran_out = false;
        self.work = 0;
        self.deadline = self
            .time_limit
            .and_then(|limit| std::time::Instant::now().checked_add(limit));
    }

    /// Ends the clock that runs. What ran out of time stays late.
    pub(crate) fn stop_the_clock(&mut self) {
        self.deadline = None;
        self.ran_out = false;
    }

    /// Counts bytes that the formula running now is about to hold. False when
    /// that is more than there is memory for: the formula is then an error,
    /// and what it still has to evaluate is left.
    pub(crate) fn hold(&mut self, bytes: usize) -> bool {
        self.held = self.held.saturating_add(bytes);
        !self.refuse_when_full()
    }

    /// Whether the formulas running now hold more than there is memory for: the
    /// one that runs is then an error, whatever it makes of what it reads.
    #[inline]
    pub(crate) fn refuse_when_full(&mut self) -> bool {
        let full = self.held.saturating_add(self.spilled) > self.memory_limit;
        if full && self.refused.is_none() {
            self.refused = Some((
                Error::ERROR,
                "The arrays of the formula need more memory than there is".to_string(),
            ));
        }
        full
    }

    /// Checks the size of an array before it is put together from others
    /// (`array_size::check_size`), and that there is memory for it beside what
    /// is held. It is held once it is made.
    pub(crate) fn check_size(
        &mut self,
        rows: usize,
        columns: usize,
        from: usize,
        cell: CellReferenceIndex,
    ) -> Result<(), CalcResult> {
        check_size(rows, columns, from, cell)?;
        let held = self.held;
        let fits = self.hold(size(rows, columns).saturating_mul(NODE));
        self.held = held;
        if fits {
            Ok(())
        } else {
            Err(CalcResult::new_error(Error::ERROR, cell, String::new()))
        }
    }

    /// Counts the cells that an array is about to be written to. False when
    /// there is no memory for them.
    pub(crate) fn spill(&mut self, cells: usize) -> bool {
        let bytes = cells.saturating_mul(std::mem::size_of::<Cell>());
        let all = self.spilled.saturating_add(bytes);
        if all > self.memory_limit {
            return false;
        }
        self.spilled = all;
        true
    }

    /// Whether the evaluation that runs is past its deadline, one more node,
    /// cell or row counted. The clock is looked at now and then.
    #[inline]
    pub(crate) fn out_of_time(&mut self) -> bool {
        let Some(deadline) = self.deadline else {
            return false;
        };
        if !self.ran_out {
            self.work += 1;
            if self.work >= WORK_PER_LOOK {
                self.work = 0;
                self.ran_out = std::time::Instant::now() >= deadline;
            }
        }
        self.ran_out
    }

    /// `out_of_time` for a step of a function's own loop over numbers, one of
    /// about so many multiplications.
    pub(crate) fn out_of_time_for(&mut self, products: usize) -> bool {
        let work = u32::try_from(products / PRODUCTS_PER_WORK).unwrap_or(u32::MAX);
        self.work = self.work.saturating_add(work).min(WORK_PER_LOOK);
        self.out_of_time()
    }

    /// `out_of_time` for so many cells of a range, read in one go.
    #[inline]
    pub(crate) fn out_of_time_for_cells(&mut self, cells: usize) -> bool {
        if self.deadline.is_none() {
            return false;
        }
        let work = u32::try_from(cells / CELLS_PER_WORK).unwrap_or(u32::MAX);
        self.work = self.work.saturating_add(work).min(WORK_PER_LOOK);
        self.out_of_time()
    }

    /// `out_of_time` for a row of a range that is read row by row: a wide row
    /// counts for its cells, and of narrow ones every 64th for all 64.
    #[inline]
    pub(crate) fn out_of_time_for_row(&mut self, row: i32, width: usize) -> bool {
        if width >= 64 {
            self.out_of_time_for_cells(width)
        } else if row & 63 == 0 {
            self.out_of_time_for_cells(64 * width)
        } else {
            self.ran_out
        }
    }

    /// See `Model::record_seen`. Here so that a read can be put on record
    /// while the sheet it was made in is still borrowed.
    pub(crate) fn record_seen(&mut self, position: CellReferenceIndex, seen: Seen) {
        if !self.in_pass || !self.record_reads {
            return;
        }
        if let Some(root) = self.root {
            let record = self.seen.entry(key(position)).or_default();
            let slot = match seen {
                Seen::Empty => &mut record.empty,
                Seen::Occupied => &mut record.occupied,
            };
            if slot.is_none() {
                *slot = Some(root);
            }
        }
    }
}

/// Below this many formulas to run again, `evaluate_changes` runs them,
/// however many there are in all: either way is quick.
const FEW_FORMULAS: usize = 1024;

/// What `Model::survey` finds
#[derive(Default)]
struct Survey {
    formulas: Vec<CellReferenceIndex>,
    dynamic_anchors: Vec<CellReferenceIndex>,
    dynamic_spills: Vec<(CellReferenceIndex, Cell)>,
}

impl<'a> Model<'a> {
    /// Evaluates every formula in the workbook.
    ///
    /// Runs passes until one completes without a restart. `RestartLog` learns
    /// from each restart, reorders the anchors and marks what it proves
    /// circular; see there for why the loop ends. A marked anchor stores
    /// `#CIRC!` and keeps no spill cells: its stale cells are dropped when it
    /// is marked, so there is nothing of it to read or to contradict.
    pub fn evaluate(&mut self) {
        self.begin();
        self.evaluate_everything();
        self.end();
    }

    /// Starts an evaluation and its clock. The one before may not have ended
    /// (it panicked): what it left is forgotten, and this one runs every
    /// formula.
    fn begin(&mut self) {
        if self.evaluation.running {
            self.dependencies.ready = false;
            self.evaluation.in_pass = false;
            self.evaluation.root = None;
            self.evaluation.depth = 0;
            self.evaluation.lambda_depth = 0;
            self.evaluation.refused = None;
        }
        self.evaluation.running = true;
        self.evaluation.held = 0;
        self.evaluation.spilled = 0;
        self.evaluation.wind_clock();
    }

    fn end(&mut self) {
        self.evaluation.running = false;
        self.evaluation.stop_the_clock();
    }

    fn evaluate_everything(&mut self) {
        // A full evaluation runs every formula: those late before too
        self.evaluation.late.clear();
        self.evaluate_passes();
    }

    /// How long an evaluation may take, `None` for as long as it needs. Past
    /// it, every formula not done yet holds `#CALC!`, "not calculated in
    /// time": the one that runs when the time is up, those that read it and
    /// those not run yet. The others keep the values they came to. The clock
    /// is looked at every so many nodes, cells and rows, and between the steps
    /// of the matrix functions (MMULT, MINVERSE, MDETERM, LINEST and those like
    /// it). Another function at work on an array of its own does not stop
    /// before it is done with it.
    ///
    /// The conditional formats are read after that, and have as long again:
    /// what they have not come to by then is not drawn, and no formula is late
    /// for it.
    ///
    /// An evaluation of the changes runs such a formula again only when its
    /// formula or what it read is written ([`Model::late_cells`]).
    pub fn set_evaluation_time_limit(&mut self, limit: Option<std::time::Duration>) {
        self.evaluation.time_limit = limit;
    }

    /// How much memory the arrays of an evaluation may take together, in bytes:
    /// those that a formula holds while it runs, with those of the formulas
    /// that wait for it, and the cells that arrays are spilled into. A formula
    /// that needs more is `#ERROR!`. `None` is the limit a model starts with.
    pub fn set_evaluation_memory_limit(&mut self, bytes: Option<usize>) {
        self.evaluation.memory_limit = bytes.unwrap_or(MAX_HELD);
    }

    /// The formulas that hold `#CALC!` because an evaluation ran out of time,
    /// in order.
    pub fn late_cells(&self) -> Vec<CellReferenceIndex> {
        let mut late: Vec<CellReferenceIndex> = self
            .evaluation
            .late
            .iter()
            .map(|key| reference_of(*key))
            .collect();
        late.sort_unstable_by_key(|cell| (cell.sheet, cell.row, cell.column));
        late
    }

    fn evaluate_passes(&mut self) {
        self.evaluation.formulas_run = 0;
        let Survey {
            formulas,
            dynamic_anchors,
            dynamic_spills,
        } = self.survey();
        self.sync_anchor_order(dynamic_anchors);
        // Every pass starts from the same sheet: what an abandoned pass wrote
        // is undone. This is what makes a pass a function of the anchor order.
        // The only changes to that sheet within an evaluation are the dropping
        // of stale spill cells: an anchor's own when it gave them up, a marked
        // anchor's when it is marked. The formula cells stay where they are
        // throughout, so they are found once.
        let mut spills_before = dynamic_spills;
        let mut log = RestartLog::new();
        while let Some(restart) = self.run_pass(&log.circular, &formulas) {
            let marked = log.record(&restart, &mut self.evaluation.anchor_order);
            let marked: HashSet<CellKey, KeyBuild> = marked.into_iter().map(key).collect();
            let stale: HashSet<CellKey, KeyBuild> = match restart {
                Restart::StaleCells(_, cells) => cells.into_iter().collect(),
                _ => HashSet::default(),
            };
            spills_before.retain(|(position, cell)| {
                let of_marked = match cell {
                    Cell::SpillCell { a, .. } => marked.contains(&(position.sheet, a.0, a.1)),
                    _ => false,
                };
                !stale.contains(&key(*position)) && !of_marked
            });
            self.restore_dynamic_spills(&spills_before);
        }
        self.evaluation.restarts_in_last_evaluation = log.restarts;
        self.dependencies.index_all();
        self.evaluate_conditional_formatting();
        // What the evaluation wrote is not news to the next one
        self.take_changes();
    }

    /// What has been written to the sheets since the last evaluation, by
    /// sheet, and a fresh record.
    fn take_changes(&mut self) -> Vec<Changes> {
        self.workbook
            .worksheets
            .iter_mut()
            .map(|worksheet| worksheet.sheet_data.take_changes())
            .collect()
    }

    /// Evaluates what changed since the last evaluation: the formulas that
    /// read a cell written since, the formulas that read those, and so on,
    /// and the formulas that call a volatile function. The others keep the
    /// values they have, which are what a full evaluation would give them.
    /// Returns what changed: the cells written and the formulas whose value
    /// changed, or that everything may have (`full`).
    ///
    /// It evaluates everything (`evaluate`) when it cannot be sure to give
    /// the same values: before a first full evaluation, after rows or
    /// columns moved or a row was hidden or shown, when a dynamic array or
    /// a CSE array is among what changed or what reads it (where an array
    /// spills depends on the order of evaluation), and when a circular
    /// reference is met (which formulas end up `#CIRC!` depends on it too);
    /// and when more than half of the formulas would run (and more than
    /// `FEW_FORMULAS`), since a full evaluation then costs less.
    pub fn evaluate_changes(&mut self) -> EvaluationChanges {
        self.begin();
        let changes = self.evaluate_changes_now();
        self.end();
        changes
    }

    fn evaluate_changes_now(&mut self) -> EvaluationChanges {
        self.evaluation.formulas_run = 0;
        let changes = self.take_changes();
        if !self.dependencies.ready || changes.iter().any(Changes::anything) {
            return self.evaluate_all_changes();
        }
        let written: Vec<Rect> = changes
            .iter()
            .enumerate()
            .flat_map(|(sheet, changes)| {
                changes.areas().iter().map(move |area| Rect {
                    sheet: sheet as u32,
                    row1: area.row1,
                    column1: area.column1,
                    row2: area.row2,
                    column2: area.column2,
                })
            })
            .collect();
        if written.iter().any(|area| self.touches_an_array(area)) {
            return self.evaluate_all_changes();
        }

        // What runs again: the formulas written, and everything that reads
        // what changed, through formulas that read formulas
        let mut dirty: HashSet<CellKey, KeyBuild> = HashSet::default();
        let mut queue: Vec<Rect> = Vec::new();
        for area in &written {
            // The formulas that were there, which may be gone
            for formula in self.dependencies.formulas_within(area) {
                self.dependencies.forget(formula);
            }
            // a late one written over is no longer late; one written again runs below
            self.evaluation.late.retain(|late| !area.contains(*late));
            for formula in self.formulas_in(area) {
                dirty.insert(formula);
            }
            queue.push(*area);
        }
        for formula in self.dependencies.volatile.iter() {
            // One that ran out of time runs again when what it read changes
            if self.evaluation.late.contains(formula) {
                continue;
            }
            if dirty.insert(*formula) {
                queue.push(Rect::cell(*formula));
            }
        }
        let mut readers = Vec::new();
        while let Some(area) = queue.pop() {
            readers.clear();
            self.dependencies.readers_of(&area, &mut readers);
            for reader in readers.drain(..) {
                if dirty.insert(reader) {
                    queue.push(Rect::cell(reader));
                }
            }
        }
        // When most formulas run again, running them all is cheaper: a full
        // pass keeps no account of what it runs
        if dirty.len() > FEW_FORMULAS && dirty.len() * 2 > self.dependencies.formula_count() {
            return self.evaluate_all_changes();
        }
        let mut order: Vec<CellKey> = dirty.into_iter().collect();
        order.sort_unstable();
        let mut before = Vec::with_capacity(order.len());
        for formula in &order {
            let reference = reference_of(*formula);
            let cell = self.fetch_cell(reference).map(|cell| cell.into_owned());
            match &cell {
                Some(Cell::CellFormula { .. }) => {}
                // An array is a full evaluation's business, and so is a
                // formula that was on a cycle
                Some(Cell::ArrayFormula { .. }) | Some(Cell::SpillCell { .. }) => {
                    return self.evaluate_all_changes()
                }
                _ => {}
            }
            if self.evaluation.circular.contains(formula) {
                return self.evaluate_all_changes();
            }
            before.push(cell);
        }

        // The order of what they read, precedents first, from the reads of their last run: a formula whose
        // precedents kept their values, whose reads were not written and that is not volatile keeps its value, and
        // need not run, nor make its readers run (the early cutoff of issue 849)
        let dirty: HashSet<CellKey, KeyBuild> = order.iter().copied().collect();
        let mut dependents: HashMap<CellKey, Vec<CellKey>, KeyBuild> = HashMap::default();
        let mut precedents: HashMap<CellKey, Vec<CellKey>, KeyBuild> = HashMap::default();
        let mut found = Vec::new();
        for formula in &order {
            found.clear();
            self.dependencies
                .readers_of(&Rect::cell(*formula), &mut found);
            found.sort_unstable();
            found.dedup();
            for reader in &found {
                if reader != formula && dirty.contains(reader) {
                    dependents.entry(*formula).or_default().push(*reader);
                    precedents.entry(*reader).or_default().push(*formula);
                }
            }
        }
        let saved: HashMap<CellKey, (Vec<Rect>, bool), KeyBuild> = order
            .iter()
            .map(|formula| {
                (
                    *formula,
                    (
                        self.dependencies.reads_of(*formula),
                        self.dependencies.volatile.contains(formula),
                    ),
                )
            })
            .collect();
        let before: HashMap<CellKey, Option<Cell>, KeyBuild> =
            order.iter().copied().zip(before).collect();
        // Every one of them reads as not evaluated, so that a reference that comes to one of them now, which the
        // reads of the last run do not show, evaluates it first
        for formula in &order {
            self.evaluation.cells.remove(formula);
            self.dependencies.forget(*formula);
        }
        let state = &mut self.evaluation;
        state.stack.clear();
        state.seen.clear();
        state.seen_ranges.clear();
        state.restart = None;
        state.depth = 0;
        state.unwinding = false;
        state.in_pass = true;
        state.record_reads = false;
        let circular_before = state.circular.len();
        self.clear_variable_stack();
        self.clear_lambdas();
        let mut waiting: HashMap<CellKey, usize, KeyBuild> = precedents
            .iter()
            .map(|(formula, list)| (*formula, list.len()))
            .collect();
        let mut ready: VecDeque<CellKey> = order
            .iter()
            .filter(|formula| !waiting.contains_key(*formula))
            .copied()
            .collect();
        let mut changed: HashSet<CellKey, KeyBuild> = HashSet::default();
        let mut ran: Vec<CellKey> = Vec::new();
        let mut taken = 0;
        while let Some(formula) = ready.pop_front() {
            taken += 1;
            let reference = reference_of(formula);
            let is_formula = matches!(
                self.fetch_cell(reference).as_deref(),
                Some(Cell::CellFormula { .. })
            );
            if is_formula {
                let (reads, volatile) = &saved[&formula];
                let pulled = self.evaluation.cells.get(&formula) == Some(&CellState::Evaluated);
                let must = pulled
                    || *volatile
                    || written.iter().any(|area| area.contains(formula))
                    || reads
                        .iter()
                        .any(|read| written.iter().any(|area| area.intersects(read)))
                    || precedents
                        .get(&formula)
                        .is_some_and(|list| list.iter().any(|p| changed.contains(p)));
                if must {
                    if !pulled {
                        self.evaluation.root = Some(reference);
                        self.evaluate_cell(reference);
                        if self.evaluation.restart.is_some() {
                            break;
                        }
                    }
                    ran.push(formula);
                    let after = self.fetch_cell(reference).map(|cell| cell.into_owned());
                    if before.get(&formula) != Some(&after) {
                        changed.insert(formula);
                    }
                } else {
                    // It keeps its value, and what it read
                    self.evaluation.cells.insert(formula, CellState::Evaluated);
                    self.dependencies.restore(formula, reads.clone(), *volatile);
                }
            }
            for reader in dependents
                .get(&formula)
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                if let Some(count) = waiting.get_mut(reader) {
                    *count -= 1;
                    if *count == 0 {
                        ready.push_back(*reader);
                    }
                }
            }
        }
        self.evaluation.in_pass = false;
        self.evaluation.root = None;
        // A loop among them never empties the queue: a cycle, a full evaluation's business
        if self.evaluation.restart.is_some()
            || self.evaluation.circular.len() != circular_before
            || taken < order.len()
        {
            return self.evaluate_all_changes();
        }
        for formula in &ran {
            self.dependencies.index(*formula);
        }
        self.evaluate_conditional_formatting();
        self.take_changes();

        let mut areas: Vec<Area> = written
            .iter()
            .map(|area| Area {
                sheet: area.sheet,
                row: area.row1,
                column: area.column1,
                width: area.column2 - area.column1 + 1,
                height: area.row2 - area.row1 + 1,
            })
            .collect();
        for formula in &order {
            if written.iter().any(|area| area.contains(*formula)) {
                continue;
            }
            if changed.contains(formula) {
                areas.push(Area {
                    sheet: formula.0,
                    row: formula.1,
                    column: formula.2,
                    width: 1,
                    height: 1,
                });
            }
        }
        EvaluationChanges {
            full: false,
            areas,
            formulas_run: self.evaluation.formulas_run,
        }
    }

    /// `evaluate`, said as a change of everything.
    fn evaluate_all_changes(&mut self) -> EvaluationChanges {
        self.evaluate_everything();
        EvaluationChanges {
            full: true,
            areas: Vec::new(),
            formulas_run: self.evaluation.formulas_run,
        }
    }

    /// Whether an area holds or overlaps a dynamic array's anchor or its
    /// area, or a cell written by any array.
    fn touches_an_array(&self, area: &Rect) -> bool {
        for anchor in &self.evaluation.anchor_order {
            let (width, height) = match self.fetch_cell(*anchor).as_deref() {
                Some(Cell::ArrayFormula { r, .. }) => *r,
                _ => (1, 1),
            };
            let spill = Rect {
                sheet: anchor.sheet,
                row1: anchor.row,
                column1: anchor.column,
                row2: anchor.row + height.max(1) - 1,
                column2: anchor.column + width.max(1) - 1,
            };
            if spill.intersects(area) {
                return true;
            }
        }
        // A CSE array is not among the anchors: look at the cells, as far as
        // it is cheap to
        if (area.row2 - area.row1 + 1) as i64 * (area.column2 - area.column1 + 1) as i64 <= 4096 {
            let Ok(worksheet) = self.workbook.worksheet(area.sheet) else {
                return false;
            };
            for row in area.row1..=area.row2 {
                for (_, cell) in
                    worksheet
                        .sheet_data
                        .cells_in_row_between(row, area.column1, area.column2)
                {
                    if matches!(*cell, Cell::ArrayFormula { .. } | Cell::SpillCell { .. }) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// The formula cells in an area.
    fn formulas_in(&self, area: &Rect) -> Vec<CellKey> {
        let Ok(worksheet) = self.workbook.worksheet(area.sheet) else {
            return Vec::new();
        };
        if worksheet.shared_formulas.is_empty() {
            return Vec::new();
        }
        let mut found = Vec::new();
        for row in area.row1..=area.row2 {
            for (column, cell) in
                worksheet
                    .sheet_data
                    .cells_in_row_between(row, area.column1, area.column2)
            {
                if cell.has_formula() {
                    found.push((area.sheet, row, column));
                }
            }
        }
        found
    }

    /// Sets how many formulas deep the evaluation may recurse. A formula that
    /// reads a formula that reads a formula, and so on, uses the stack of the
    /// thread for every step. Beyond this limit the evaluation unwinds and
    /// carries on from where it stopped instead of going deeper, so the limit
    /// bounds the stack used and never changes a result. Lower it where the
    /// stack is small. The least it can be is 1. See also
    /// `set_max_evaluation_stack`: whichever limit is reached first applies.
    pub fn set_max_evaluation_depth(&mut self, max_depth: usize) {
        self.evaluation.max_depth = max_depth.max(1);
    }

    /// The limit set by `set_max_evaluation_depth`.
    pub fn get_max_evaluation_depth(&self) -> usize {
        self.evaluation.max_depth
    }

    /// Sets how many bytes of stack the evaluation may use before it unwinds,
    /// counted from the first formula of the recursion. The evaluation can
    /// overshoot by what one formula needs, so leave room: a quarter of the
    /// stack is a reasonable value.
    pub fn set_max_evaluation_stack(&mut self, bytes: usize) {
        self.evaluation.max_stack = bytes;
    }

    /// The limit set by `set_max_evaluation_stack`.
    pub fn get_max_evaluation_stack(&self) -> usize {
        self.evaluation.max_stack
    }

    /// The sheets that can hold a formula, with their index. A formula cell
    /// points into the shared formulas of its sheet, so a sheet that has none
    /// holds only constants: no formula, no anchor, and no spill cell that
    /// still has one. Such a sheet is not walked at all. In a workbook that is
    /// mostly data, walking the constants cost more than running the formulas.
    fn sheets_with_formulas(&self) -> impl Iterator<Item = (u32, &Worksheet)> {
        self.workbook
            .worksheets
            .iter()
            .enumerate()
            .filter(|(_, worksheet)| !worksheet.shared_formulas.is_empty())
            .map(|(sheet, worksheet)| (sheet as u32, worksheet))
    }

    /// What an evaluation needs to know about the sheet before it starts,
    /// found in one walk over the cells: every formula cell, in natural
    /// `(sheet, row, column)` order (the other cells are left out: there is
    /// nothing to evaluate in a constant, and a spill cell holds what its
    /// anchor, a formula, writes); the dynamic anchors among them, in the same
    /// order; and the dynamic anchors with their spill cells as they are now,
    /// what `dynamic_spills` finds. On a sheet of a million constants the
    /// walk costs more than the formulas do, so it is made once, not three
    /// times.
    fn survey(&self) -> Survey {
        let mut survey = Survey::default();
        for (sheet, worksheet) in self.sheets_with_formulas() {
            for (row, column, cell) in worksheet.sheet_data.cells() {
                let position = CellReferenceIndex { sheet, row, column };
                match &*cell {
                    Cell::CellFormula { .. } => survey.formulas.push(position),
                    Cell::ArrayFormula { kind, .. } => {
                        survey.formulas.push(position);
                        if matches!(kind, ArrayKind::Dynamic) {
                            survey.dynamic_anchors.push(position);
                            survey.dynamic_spills.push((position, cell.into_owned()));
                        }
                    }
                    Cell::SpillCell { .. } if self.belongs_to_a_dynamic_array(position, &cell) => {
                        survey.dynamic_spills.push((position, cell.into_owned()));
                    }
                    _ => {}
                }
            }
        }
        survey
    }

    /// Every dynamic anchor and every spill cell of a dynamic anchor, as they
    /// are now, in natural order, which is the order the sheets give their
    /// cells in.
    fn dynamic_spills(&self) -> Vec<(CellReferenceIndex, Cell)> {
        let mut found = Vec::new();
        for (sheet, worksheet) in self.sheets_with_formulas() {
            for (row, column, cell) in worksheet.sheet_data.cells() {
                if !matches!(*cell, Cell::ArrayFormula { .. } | Cell::SpillCell { .. }) {
                    continue;
                }
                let position = CellReferenceIndex { sheet, row, column };
                if self.belongs_to_a_dynamic_array(position, &cell) {
                    found.push((position, cell.into_owned()));
                }
            }
        }
        found
    }

    /// Puts the dynamic anchors and their spill cells back to `snapshot`,
    /// removing the spill cells written since.
    fn restore_dynamic_spills(&mut self, snapshot: &[(CellReferenceIndex, Cell)]) {
        let written_since: Vec<CellReferenceIndex> = self
            .dynamic_spills()
            .into_iter()
            .filter(|(_, cell)| matches!(cell, Cell::SpillCell { .. }))
            .map(|(position, _)| position)
            .collect();
        for position in written_since {
            if let Ok(worksheet) = self.workbook.worksheet_mut(position.sheet) {
                let _ = worksheet.cell_clear_contents(position.row, position.column);
            }
        }
        for (position, cell) in snapshot {
            if let Ok(worksheet) = self.workbook.worksheet_mut(position.sheet) {
                let _ = worksheet.update_cell(position.row, position.column, cell.clone());
            }
        }
    }

    fn belongs_to_a_dynamic_array(&self, position: CellReferenceIndex, cell: &Cell) -> bool {
        match cell {
            Cell::ArrayFormula {
                kind: ArrayKind::Dynamic,
                ..
            } => true,
            Cell::SpillCell { a, .. } => matches!(
                self.fetch_cell(CellReferenceIndex {
                    sheet: position.sheet,
                    row: a.0,
                    column: a.1,
                })
                .as_deref(),
                Some(Cell::ArrayFormula {
                    kind: ArrayKind::Dynamic,
                    ..
                })
            ),
            _ => false,
        }
    }

    /// Brings `anchor_order` in line with the dynamic anchors that exist now,
    /// given in natural order: anchors that are gone are dropped, new ones are
    /// appended in natural order, the rest keep their relative order.
    fn sync_anchor_order(&mut self, current: Vec<CellReferenceIndex>) {
        let current_set: HashSet<CellReferenceIndex> = current.iter().copied().collect();
        let order = &mut self.evaluation.anchor_order;
        order.retain(|anchor| current_set.contains(anchor));
        let known: HashSet<CellReferenceIndex> = order.iter().copied().collect();
        order.extend(current.into_iter().filter(|a| !known.contains(a)));
    }

    /// One pass over the workbook: anchors first, then every formula, given
    /// in natural order. Returns the reason the pass had to be abandoned, if
    /// any.
    fn run_pass(
        &mut self,
        circular_anchors: &[CellKey],
        formulas: &[CellReferenceIndex],
    ) -> Option<Restart> {
        let state = &mut self.evaluation;
        state.cells.clear();
        state.stack.clear();
        state.seen.clear();
        state.seen_ranges.clear();
        state.restart = None;
        state.depth = 0;
        state.held = 0;
        state.spilled = 0;
        state.unwinding = false;
        state.circular = circular_anchors.iter().copied().collect();
        state.in_pass = true;
        // Every formula records what it reads again
        self.dependencies.clear();
        let state = &mut self.evaluation;
        // What a formula read is put on record to be contradicted by an
        // anchor's spill. With no dynamic anchor in the workbook nothing
        // spills and nothing can contradict a read, so none is recorded: on a
        // large sheet the records were a good part of the pass.
        state.record_reads = !state.anchor_order.is_empty();
        // dynamic links (HYPERLINK) are rebuilt on every evaluation
        self.links.clear();
        self.clear_variable_stack();
        self.clear_lambdas();

        let anchors = self.evaluation.anchor_order.clone();
        let mut restart = None;
        for cell in anchors.into_iter().chain(formulas.iter().copied()) {
            self.evaluation.root = Some(cell);
            self.evaluate_cell(cell);
            if self.evaluation.restart.is_some() {
                restart = self.evaluation.restart.take();
                break;
            }
        }
        self.evaluation.in_pass = false;
        self.evaluation.root = None;
        restart
    }

    /// The value of a cell, evaluating it first if it is a formula that has
    /// not been evaluated in this pass. Reads are performed on behalf of the
    /// cell on top of the stack.
    pub(crate) fn evaluate_cell(&mut self, cell_reference: CellReferenceIndex) -> CalcResult {
        if self.evaluation.restart.is_some() || self.evaluation.unwinding {
            // The pass is being abandoned, or the recursion is unwinding;
            // nothing computed now is kept. This comes before anything is put
            // on record: a read that was not made is nobody's dependency. The
            // function that reads goes on, over a long range for a while, so
            // the clock is looked at here as for any other cell.
            return if self.evaluation.out_of_time() {
                not_in_time(cell_reference)
            } else {
                CalcResult::EmptyCell
            };
        }
        // The cell is looked at, not cloned: what is needed of it is copied
        // out, and the sheet is free again before anything else is evaluated.
        enum Found {
            Nothing,
            Spill((i32, i32)),
            Formula(FormulaCell),
            Constant(CalcResult),
        }
        let found = match self.fetch_cell(cell_reference).as_deref() {
            None | Some(Cell::EmptyCell { .. }) => Found::Nothing,
            Some(Cell::SpillCell { a, .. }) => Found::Spill(*a),
            Some(cell) => match FormulaCell::of(cell) {
                Some(formula_cell) => Found::Formula(formula_cell),
                None => Found::Constant(self.get_cell_value(cell, cell_reference)),
            },
        };
        // Past the deadline what is read is the error, which the formula that
        // reads it then holds; a formula is stored as late (`run_top`)
        if !matches!(found, Found::Formula(_)) && self.evaluation.out_of_time() {
            return not_in_time(cell_reference);
        }
        match found {
            Found::Nothing => {
                self.record_seen(cell_reference, Seen::Empty);
                CalcResult::EmptyCell
            }
            Found::Spill(anchor) => self.evaluate_spill_cell(cell_reference, anchor),
            Found::Formula(formula_cell) => {
                self.evaluate_formula_cell(cell_reference, formula_cell)
            }
            Found::Constant(value) => value,
        }
    }

    /// A spill cell holds what its anchor wrote. Only a value written by the
    /// anchor in the current pass is a value; anything else is either the
    /// anchor's business (a CSE area is fixed and forwards to its anchor) or a
    /// leftover of a previous evaluation, which is read as empty or triggers a
    /// restart so that the anchor runs first.
    fn evaluate_spill_cell(
        &mut self,
        cell_reference: CellReferenceIndex,
        anchor: (i32, i32),
    ) -> CalcResult {
        let anchor_reference = CellReferenceIndex {
            sheet: cell_reference.sheet,
            row: anchor.0,
            column: anchor.1,
        };
        let kind = match self.fetch_cell(anchor_reference).as_deref() {
            Some(Cell::ArrayFormula { kind, .. }) => Some(kind.clone()),
            _ => None,
        };
        let Some(kind) = kind else {
            // An orphan: its anchor is gone. Nothing will ever write it again.
            self.record_seen(cell_reference, Seen::Empty);
            return CalcResult::EmptyCell;
        };
        let anchor_state = self.evaluation.cells.get(&key(anchor_reference)).copied();
        match (kind, anchor_state) {
            // Written by the anchor in this pass.
            (_, Some(CellState::Evaluated)) => self.stored_value(cell_reference),
            // A CSE area is fixed: its anchor is evaluated first and the cell
            // holds what it wrote. If the anchor is running, this read closes a
            // cycle, which `evaluate_cell` reports.
            (ArrayKind::Cse, Some(CellState::Evaluating)) => self.evaluate_cell(anchor_reference),
            (ArrayKind::Cse, None) => {
                self.evaluate_cell(anchor_reference);
                self.stored_value(cell_reference)
            }
            // The anchor is running and this read is on its behalf: the area
            // counts as empty until the anchor commits. If the anchor then
            // writes this position, its inputs depended on its own output.
            (ArrayKind::Dynamic, Some(CellState::Evaluating)) => {
                self.record_seen(cell_reference, Seen::Empty);
                CalcResult::EmptyCell
            }
            // Left over from a previous evaluation: the anchor should have run
            // before anyone read its cells. Restart with it before the reader.
            // Outside a pass there is no driver, so the anchor is simply
            // evaluated now.
            (ArrayKind::Dynamic, None) => {
                if self.evaluation.in_pass {
                    // Inside a pass the driver has always set the root.
                    let reader = self.evaluation.root.unwrap_or(anchor_reference);
                    self.evaluation.restart = Some(Restart::StaleRead {
                        anchor: anchor_reference,
                        reader,
                    });
                    CalcResult::EmptyCell
                } else {
                    self.evaluate_cell(anchor_reference);
                    self.stored_value(cell_reference)
                }
            }
        }
    }

    fn evaluate_formula_cell(
        &mut self,
        cell_reference: CellReferenceIndex,
        cell: FormulaCell,
    ) -> CalcResult {
        let key = key(cell_reference);
        match self.evaluation.cells.get(&key) {
            Some(CellState::Evaluating) => {
                self.mark_cycle(cell_reference);
                return circular_reference(cell_reference);
            }
            Some(CellState::Evaluated) => {
                // Read as a constant is, and counted as one: the formula that
                // reads it is late when the time is up
                self.evaluation.out_of_time();
                // A late formula's error, kept from an evaluation that ran out of time: whatever reads it is late,
                // not what IFERROR or COUNT would make of the error
                if self.evaluation.depth > 0 && self.evaluation.late.contains(&key) {
                    self.evaluation.refused = Some((Error::CALC, NOT_IN_TIME.to_string()));
                }
                return self.stored_value(cell_reference);
            }
            None => {}
        }
        self.evaluation.cells.insert(key, CellState::Evaluating);
        // Everything above this length is this cell and what it needs.
        let base = self.evaluation.stack.len();
        self.evaluation.stack.push(cell_reference);
        if self.too_deep() {
            // Too deep. The cell is not run: it stays on the stack, still
            // `Evaluating`, and so will every cell above it as the recursion
            // unwinds. They are run again from the top once it has.
            self.evaluation.unwinding = true;
            return CalcResult::EmptyCell;
        }
        let result = self.run_top(cell_reference, cell);
        if self.evaluation.depth > 0 || !self.evaluation.unwinding {
            return result;
        }
        // This is the outermost formula and the recursion below it got too
        // deep. It has unwound: nothing is running, and the stack holds this
        // cell and the cells it is waiting for, the deepest on top, none of
        // them evaluated. Run them from the top. A cell that completes leaves
        // the stack and the one below finds it evaluated. A cell that reads
        // further down than the limit allows unwinds again, with more cells on
        // the stack, and the replay carries on from the new top. Every cell is
        // pushed once in a pass, so this ends.
        self.replay(base);
        if self.evaluation.restart.is_some() {
            return CalcResult::EmptyCell;
        }
        self.stored_value(cell_reference)
    }

    /// Whether the recursion has gone as deep as it is allowed to, in formulas
    /// or in stack. Never true for the outermost formula, which has to run.
    fn too_deep(&mut self) -> bool {
        let here = address();
        if self.evaluation.depth == 0 {
            self.evaluation.stack_base = here;
            return false;
        }
        // What goes on with a stack of its own leaves the most of it to a
        // formula that it reads
        let used_too_much = match used_apart() {
            Some(used) => used > APART / 4,
            None => self.evaluation.stack_base.abs_diff(here) >= self.evaluation.max_stack,
        };
        used_too_much || self.evaluation.depth >= self.evaluation.max_depth
    }

    /// Runs the cells left on the stack above `base` by an unwind, from the
    /// top, until they are all evaluated or the pass is abandoned.
    fn replay(&mut self, base: usize) {
        while self.evaluation.unwinding {
            self.evaluation.unwinding = false;
            while self.evaluation.stack.len() > base
                && !self.evaluation.unwinding
                && self.evaluation.restart.is_none()
            {
                let Some(&top) = self.evaluation.stack.last() else {
                    break;
                };
                let formula_cell = self.fetch_cell(top).as_deref().and_then(FormulaCell::of);
                match formula_cell {
                    Some(cell) => {
                        self.run_top(top, cell);
                    }
                    None => {
                        // Not expected: nothing replaces a formula during a
                        // pass. Let go of it rather than loop on it.
                        self.evaluation.stack.pop();
                        self.evaluation.cells.insert(key(top), CellState::Evaluated);
                    }
                }
            }
        }
    }

    /// Runs the formula of the cell on top of the stack, stores the result and
    /// takes the cell off the stack. If the pass is being abandoned nothing is
    /// stored. If the recursion is unwinding nothing is stored either, and the
    /// cell stays on the stack, `Evaluating`: it has not been evaluated yet.
    /// A read that closes a loop through it is then still a cycle.
    fn run_top(&mut self, cell_reference: CellReferenceIndex, cell: FormulaCell) -> CalcResult {
        let key = key(cell_reference);
        // A formula can attach a link to its cell as it runs (HYPERLINK). A
        // run that was abandoned to an unwind may have attached one on the
        // strength of values it never really read; this run decides afresh.
        if !self.links.is_empty() {
            self.links.remove(&key);
        }
        self.evaluation.depth += 1;
        self.evaluation.formulas_run += 1;
        let result = if self.evaluation.circular.contains(&key) {
            circular_reference(cell_reference)
        } else if self.evaluation.ran_out {
            // No time for it: not run
            not_in_time(cell_reference)
        } else {
            self.compute_formula(cell_reference, cell.f)
        };
        self.evaluation.depth -= 1;
        if self.evaluation.unwinding {
            return CalcResult::EmptyCell;
        }
        if self.evaluation.ran_out && !self.evaluation.in_pass {
            // A conditional format came to a formula no evaluation has run yet, and its time is up: the formula is
            // left as it was, for the next evaluation
            self.evaluation.stack.pop();
            self.evaluation.cells.remove(&key);
            return not_in_time(cell_reference);
        }
        // An array formula with a declared area writes that area, whatever it
        // comes to, and it counts before it is known whether there is time for
        // it; what a dynamic one writes is counted where it is known
        // (`spill_dynamic_array`)
        let area = match cell.array {
            Some((false, (width, height))) => width.max(0) as usize * height.max(0) as usize,
            _ => 0,
        };
        if area > 0 && self.evaluation.in_pass {
            self.evaluation.out_of_time_for_cells(area);
        }
        // One that was running when the time was up did not finish, and one that came to a late formula's error (it
        // read one, or a formula that did) is late too: what it would come to is not known
        let late = !self.evaluation.circular.contains(&key)
            && (self.evaluation.ran_out || is_not_in_time(&result));
        let result = if late {
            self.set_late(cell_reference, cell.f);
            not_in_time(cell_reference)
        } else {
            self.evaluation.late.remove(&key);
            result
        };
        // The cell may have been found on a cycle while it ran.
        let result = if self.evaluation.circular.contains(&key) {
            circular_reference(cell_reference)
        } else {
            result
        };
        let stored = if self.evaluation.restart.is_some() {
            // Abandoned pass: store nothing.
            Ok(())
        } else if area > 0 && late {
            self.set_error_without_area(cell_reference, cell, Error::CALC, NOT_IN_TIME)
        } else if area > 0 && !self.evaluation.spill(area) {
            self.set_error_without_area(cell_reference, cell, Error::SPILL, NO_ROOM_TO_SPILL)
        } else {
            self.set_cells_with_result(cell_reference, cell, &result)
        };
        if matches!(cell.array, Some((true, _)))
            && !late
            && self.evaluation.ran_out
            && self.evaluation.restart.is_none()
            && self.holds_not_in_time(cell_reference)
        {
            // There was time for the formula, not for writing its array
            self.set_late(cell_reference, cell.f);
        }
        self.evaluation.stack.pop();
        if let Err(message) = stored {
            // Not expected to happen; keep the cell from being evaluated again.
            self.evaluation.cells.insert(key, CellState::Evaluated);
            return CalcResult::new_error(Error::ERROR, cell_reference, message);
        }
        if self.evaluation.restart.is_some() {
            return CalcResult::EmptyCell;
        }
        self.evaluation.cells.insert(key, CellState::Evaluated);
        // Return what was stored, so that a dependent evaluated in this pass
        // sees the same value it would read from the sheet later: the first
        // element of a spilled array, or the error the result was turned into.
        self.stored_value(cell_reference)
    }

    /// Puts a formula that there was no time for on record: it is late, and
    /// runs again when anything it reads changes, whether it got to read it or
    /// not.
    fn set_late(&mut self, cell_reference: CellReferenceIndex, formula: i32) {
        let key = key(cell_reference);
        self.evaluation.late.insert(key);
        let node =
            Arc::clone(&self.parsed_formulas[cell_reference.sheet as usize][formula as usize].0);
        let mut reads = Vec::new();
        self.static_reads(&node, cell_reference, &mut reads, 0);
        for read in reads {
            self.dependencies.record(key, read);
        }
    }

    /// Runs the parsed formula and turns a reference into a value or an array.
    fn compute_formula(&mut self, cell_reference: CellReferenceIndex, formula: i32) -> CalcResult {
        // Shares the formula, it does not copy it.
        let node =
            Arc::clone(&self.parsed_formulas[cell_reference.sheet as usize][formula as usize].0);
        let outer = self.evaluation.refused.take();
        let calls = std::mem::take(&mut self.evaluation.lambda_depth);
        let held = self.evaluation.held;
        let result = self.evaluate_node_in_context(&node, cell_reference);
        let result = self.formula_result(result, cell_reference);
        self.evaluation.held = held;
        self.evaluation.lambda_depth = calls;
        match std::mem::replace(&mut self.evaluation.refused, outer) {
            Some((error, message)) => CalcResult::new_error(error, cell_reference, message),
            None => result,
        }
    }

    /// What a formula comes to as the value of its cell.
    fn formula_result(
        &mut self,
        result: CalcResult,
        cell_reference: CellReferenceIndex,
    ) -> CalcResult {
        match result {
            CalcResult::Range { left, right } => {
                if left == right {
                    self.evaluate_cell(left)
                } else {
                    let height = right.row - left.row + 1;
                    let width = right.column - left.column + 1;
                    if cell_reference.row + height - 1 > LAST_ROW
                        || cell_reference.column + width - 1 > LAST_COLUMN
                    {
                        CalcResult::new_error(
                            Error::SPILL,
                            cell_reference,
                            "Spill would exceed worksheet bounds".to_string(),
                        )
                    } else {
                        CalcResult::Array(self.evaluate_range(left, right))
                    }
                }
            }
            CalcResult::Lambda(_) => CalcResult::new_error(
                Error::CALC,
                cell_reference,
                "A LAMBDA was returned but not called".to_string(),
            ),
            result => result,
        }
    }

    /// The value currently stored at a position, empty if there is no cell.
    fn stored_value(&self, cell_reference: CellReferenceIndex) -> CalcResult {
        match self.fetch_cell(cell_reference) {
            Some(cell) => self.get_cell_value(&cell, cell_reference),
            None => CalcResult::EmptyCell,
        }
    }

    /// Whether the formula cell holds the error of a formula there was no time
    /// for.
    fn holds_not_in_time(&self, cell_reference: CellReferenceIndex) -> bool {
        match self.fetch_cell(cell_reference).as_deref() {
            Some(
                Cell::CellFormula {
                    v: FormulaValue::Error { ei, d },
                    ..
                }
                | Cell::ArrayFormula {
                    v: FormulaValue::Error { ei, d },
                    ..
                },
            ) => *ei == Error::CALC && d.m == NOT_IN_TIME,
            _ => false,
        }
    }

    /// A read closed a loop at `from`: every cell on the stack from `from` to the
    /// top is on the loop. They all store `#CIRC!`, whatever their formula would
    /// have made of the error, so that the verdict does not depend on where the
    /// recursion entered the loop.
    fn mark_cycle(&mut self, from: CellReferenceIndex) {
        let Some(start) = self.evaluation.stack.iter().rposition(|c| *c == from) else {
            return;
        };
        for cell in &self.evaluation.stack[start..] {
            self.evaluation.circular.insert(key(*cell));
        }
    }

    /// Records what the formula being evaluated found at a position, together
    /// with the root of the current recursion, the cell the driver is
    /// evaluating. The first record of each kind is kept. Reads made outside
    /// a pass are nobody's dependency.
    pub(crate) fn record_seen(&mut self, position: CellReferenceIndex, seen: Seen) {
        self.evaluation.record_seen(position, seen);
    }

    /// Records that the formula being evaluated depends on every position of a
    /// rectangle and found them all empty, on behalf of the root. Used for the
    /// part of a whole-column or whole-row range that a walk skips because it
    /// lies outside the sheet's used area (`clip_to_used_area`).
    pub(crate) fn record_seen_empty_range(
        &mut self,
        sheet: u32,
        row1: i32,
        column1: i32,
        row2: i32,
        column2: i32,
    ) {
        if !self.evaluation.in_pass
            || !self.evaluation.record_reads
            || row1 > row2
            || column1 > column2
        {
            return;
        }
        let Some(root) = self.evaluation.root else {
            return;
        };
        let range = SeenRange {
            root,
            sheet,
            row1,
            column1,
            row2,
            column2,
        };
        let state = &mut self.evaluation;
        if state.seen_ranges.last().map(|last| last.root) != Some(root) {
            state.root_ranges.clear();
        }
        if state.root_ranges.insert(range.area()) {
            state.seen_ranges.push(range);
        }
    }

    /// Clips a whole-column or whole-row range to the sheet's used area, so
    /// that a function walking it visits only the cells that can hold
    /// something. Returns the bottom-right corner to walk to. The cells the
    /// walk will skip are put on record as read empty first: the formula
    /// depends on them, and a spill into them must restart the pass, however
    /// the used area changes while the walk runs.
    pub(crate) fn clip_to_used_area(
        &mut self,
        sheet: u32,
        row1: i32,
        column1: i32,
        row2: i32,
        column2: i32,
    ) -> Result<(i32, i32), String> {
        let whole_rows = row1 == 1 && row2 == LAST_ROW;
        let whole_columns = column1 == 1 && column2 == LAST_COLUMN;
        if !whole_rows && !whole_columns {
            return Ok((row2, column2));
        }
        let (max_row, max_column) = self.used_area(sheet)?;
        let last_row = if whole_rows { max_row } else { row2 };
        let last_column = if whole_columns { max_column } else { column2 };
        // The remainder: the rows below the used area over the whole width,
        // and the columns beyond it within the rows that are walked.
        self.record_seen_empty_range(sheet, last_row + 1, column1, row2, column2);
        self.record_seen_empty_range(sheet, row1, last_column + 1, last_row, column2);
        Ok((last_row, last_column))
    }

    /// SheetData caches the bounds across passes and updates them on writes,
    /// including spills. A removal or move invalidates them at the source.
    pub(crate) fn used_area(&self, sheet: u32) -> Result<(i32, i32), String> {
        let dimension = self
            .workbook
            .worksheet(sheet)
            .map_err(|_| format!("Invalid worksheet index: '{sheet}'"))?
            .dimension();
        Ok((dimension.max_row, dimension.max_column))
    }

    /// Checks, on behalf of the dynamic anchor about to commit, whether writing
    /// its array of `width` columns and `height` rows, or removing its own spill
    /// cells at `clears`, would contradict what a formula read earlier in this
    /// pass. If so, the pass is abandoned so that it can start again with the
    /// anchor first, and `true` is returned: the anchor must not write anything.
    /// When every contradicted read was made on the anchor's own behalf, the
    /// anchor is circular, unless only the removals contradict: then the cells
    /// were stale, and they go.
    pub(crate) fn spill_contradicts_a_read(
        &mut self,
        anchor: CellReferenceIndex,
        (width, height): (i32, i32),
        clears: &[CellKey],
    ) -> bool {
        if !self.evaluation.in_pass {
            return false;
        }
        let ranges = self.evaluation.seen_ranges.len();
        self.evaluation.out_of_time_for_cells(ranges);
        let CellReferenceIndex { sheet, row, column } = anchor;
        let (last_row, last_column) = (row + height - 1, column + width - 1);
        // The cells it writes beside its own: those to the right of the anchor,
        // and those of the rows below it
        let writes: Vec<Rect> = [(row, column + 1, row), (row + 1, column, last_row)]
            .into_iter()
            .map(|(row1, column1, row2)| Rect {
                sheet,
                row1,
                column1,
                row2,
                column2: last_column,
            })
            .filter(|area| area.row1 <= area.row2 && area.column1 <= area.column2)
            .collect();
        let seen = &self.evaluation.seen;
        // The cells that read what changes now, each once, in the order found
        let mut found: HashSet<CellKey, KeyBuild> = HashSet::default();
        let mut readers: Vec<CellReferenceIndex> = Vec::new();
        let mut contradicted = |root: CellReferenceIndex| {
            if root != anchor && found.insert(key(root)) {
                readers.push(root);
            }
        };
        let mut by_writes = false;
        for area in &writes {
            for r in area.row1..=area.row2 {
                for c in area.column1..=area.column2 {
                    if let Some(root) = seen.get(&(sheet, r, c)).and_then(|record| record.empty) {
                        contradicted(root);
                        by_writes = true;
                    }
                }
            }
        }
        for range in &self.evaluation.seen_ranges {
            let read = range.area();
            if writes.iter().any(|area| read.intersects(area)) {
                contradicted(range.root);
                by_writes = true;
            }
        }
        let mut by_clears = false;
        for position in clears {
            if let Some(root) = seen.get(position).and_then(|record| record.occupied) {
                contradicted(root);
                by_clears = true;
            }
        }
        if !by_writes && !by_clears {
            return false;
        }
        self.evaluation.restart = Some(if !readers.is_empty() {
            Restart::Conflict { anchor, readers }
        } else if by_writes {
            Restart::SelfContradiction(anchor)
        } else {
            Restart::StaleCells(anchor, clears.to_vec())
        });
        true
    }
}

fn reference_of((sheet, row, column): CellKey) -> CellReferenceIndex {
    CellReferenceIndex { sheet, row, column }
}

/// What an evaluation changed: see `Model::evaluate_changes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvaluationChanges {
    /// Everything was evaluated: any cell may have changed.
    pub full: bool,
    /// When not `full`, the areas written since the evaluation before, and
    /// each formula whose value changed.
    pub areas: Vec<Area>,
    /// How many formulas ran.
    pub formulas_run: usize,
}

/// Whether a value is the error of a formula that its evaluation had no time for.
fn is_not_in_time(result: &CalcResult) -> bool {
    matches!(result, CalcResult::Error { error: Error::CALC, message, .. } if message == NOT_IN_TIME)
}

/// Why an array is not written when there is no memory for its cells.
pub(crate) const NO_ROOM_TO_SPILL: &str =
    "The arrays of the workbook need more memory than there is";

/// The value of a formula that its evaluation had no time for.
pub(crate) fn not_in_time(cell_reference: CellReferenceIndex) -> CalcResult {
    CalcResult::new_error(Error::CALC, cell_reference, NOT_IN_TIME.to_string())
}

fn circular_reference(cell_reference: CellReferenceIndex) -> CalcResult {
    CalcResult::new_error(
        Error::CIRC,
        cell_reference,
        "Circular reference detected".to_string(),
    )
}

impl Model<'_> {
    /// What a formula at `cell` may read, from its text alone: its references and ranges, those its defined names stand
    /// for, and every sheet whole for what cannot be told before it runs (INDIRECT and OFFSET, a table, a named function,
    /// a lambda called by name). A late formula is put on record as reading them, so a change of any reruns it.
    fn static_reads(
        &mut self,
        node: &Node,
        cell: CellReferenceIndex,
        reads: &mut Vec<Rect>,
        names: usize,
    ) {
        if crate::stack::is_low() {
            return crate::stack::with_room(|| self.static_reads(node, cell, reads, names));
        }
        let position =
            |value: i32, absolute: bool, base: i32| if absolute { value } else { value + base };
        match node {
            Node::ReferenceKind {
                sheet_index,
                absolute_row,
                absolute_column,
                row,
                column,
                ..
            } => {
                let row = position(*row, *absolute_row, cell.row);
                let column = position(*column, *absolute_column, cell.column);
                reads.push(Rect {
                    sheet: *sheet_index,
                    row1: row,
                    column1: column,
                    row2: row,
                    column2: column,
                });
            }
            Node::RangeKind {
                sheet_index,
                absolute_row1,
                absolute_column1,
                row1,
                column1,
                absolute_row2,
                absolute_column2,
                row2,
                column2,
                ..
            } => {
                let (r1, r2) = (
                    position(*row1, *absolute_row1, cell.row),
                    position(*row2, *absolute_row2, cell.row),
                );
                let (c1, c2) = (
                    position(*column1, *absolute_column1, cell.column),
                    position(*column2, *absolute_column2, cell.column),
                );
                reads.push(Rect {
                    sheet: *sheet_index,
                    row1: r1.min(r2),
                    column1: c1.min(c2),
                    row2: r1.max(r2),
                    column2: c1.max(c2),
                });
            }
            Node::DefinedNameKind { name, scope, .. } => {
                match self.get_parsed_defined_name(name, *scope).ok().flatten() {
                    Some(ParsedDefinedName::CellReference(reference)) => {
                        reads.push(Rect::cell(key(reference)))
                    }
                    Some(ParsedDefinedName::RangeReference(range)) => reads.push(Rect {
                        sheet: range.left.sheet,
                        row1: range.left.row.min(range.right.row),
                        column1: range.left.column.min(range.right.column),
                        row2: range.left.row.max(range.right.row),
                        column2: range.left.column.max(range.right.column),
                    }),
                    // a name that names others, as far as that goes
                    Some(ParsedDefinedName::Formula(formula)) if names < 16 => {
                        self.static_reads(&formula, cell, reads, names + 1)
                    }
                    Some(ParsedDefinedName::Formula(_)) => self.every_sheet(reads),
                    Some(ParsedDefinedName::InvalidDefinedNameFormula) | None => {}
                }
            }
            Node::FunctionKind { kind, args } => {
                if kind.returns_reference() {
                    self.every_sheet(reads);
                }
                for arg in args {
                    self.static_reads(arg, cell, reads, names);
                }
            }
            Node::NamedFunctionKind { args, .. } => {
                self.every_sheet(reads);
                for arg in args {
                    self.static_reads(arg, cell, reads, names);
                }
            }
            Node::TableNameKind(_) | Node::NamedVariableKind { id: None, .. } => {
                self.every_sheet(reads)
            }
            Node::LambdaDefKind { body, .. } => self.static_reads(body, cell, reads, names),
            Node::LambdaCallKind { lambda, args } => {
                self.static_reads(lambda, cell, reads, names);
                for arg in args {
                    self.static_reads(arg, cell, reads, names);
                }
            }
            Node::OpUnionKind(areas) => {
                for area in areas {
                    self.static_reads(area, cell, reads, names);
                }
            }
            Node::OpRangeKind { left, right }
            | Node::OpIntersectKind { left, right }
            | Node::OpConcatenateKind { left, right }
            | Node::OpSumKind { left, right, .. }
            | Node::OpProductKind { left, right, .. }
            | Node::OpPowerKind { left, right }
            | Node::CompareKind { left, right, .. } => {
                // `A1:INDEX(...)`: the ends of a range made of references read what is between them
                if matches!(node, Node::OpRangeKind { .. }) {
                    self.every_sheet(reads);
                }
                self.static_reads(left, cell, reads, names);
                self.static_reads(right, cell, reads, names);
            }
            Node::ImplicitIntersection { child, .. } | Node::SpillRangeOperator { child } => {
                // a spill reads the area its anchor comes to, not known before it runs
                if matches!(node, Node::SpillRangeOperator { .. }) {
                    self.every_sheet(reads);
                }
                self.static_reads(child, cell, reads, names)
            }
            Node::UnaryKind { right, .. } => self.static_reads(right, cell, reads, names),
            Node::BooleanKind(_)
            | Node::NumberKind(_)
            | Node::StringKind(_)
            | Node::WrongReferenceKind { .. }
            | Node::WrongRangeKind { .. }
            | Node::ArrayKind(_)
            | Node::NamedVariableKind { .. }
            | Node::ErrorKind(_)
            | Node::ParseErrorKind(_)
            | Node::EmptyArgKind => {}
        }
    }

    /// Every cell of every sheet, as read.
    fn every_sheet(&self, reads: &mut Vec<Rect>) {
        for sheet in 0..self.workbook.worksheets.len() {
            reads.push(Rect {
                sheet: u32::try_from(sheet).unwrap_or(u32::MAX),
                row1: 1,
                column1: 1,
                row2: LAST_ROW,
                column2: LAST_COLUMN,
            });
        }
    }
}
