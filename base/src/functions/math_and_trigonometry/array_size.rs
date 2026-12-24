use crate::calc_result::CalcResult;
use crate::constants::{LAST_COLUMN, LAST_ROW};
use crate::expressions::{parser::ArrayNode, token::Error, types::CellReferenceIndex};

// Arbitrary limit to prevent creating huge arrays that would crash the program.
// A better way would be to look at the memory available
const MAX_SIZE: usize = 1_000_000;

/// The whole columns that a range read into an array may have, and as many an
/// array that is made: there is memory for a few of them at once. Under test it
/// is less, so that a test gets there without that memory.
const MAX_COLUMNS: usize = if cfg!(test) { 4 } else { 64 };
const MAX_ARRAY: usize = size(LAST_ROW as usize, MAX_COLUMNS);

/// What the arrays of an evaluation take of memory together, in bytes, unless
/// `Model::set_evaluation_memory_limit` says otherwise: the largest one and
/// 16 whole columns more.
pub(crate) const MAX_HELD: usize = (MAX_ARRAY + size(LAST_ROW as usize, 16)) * NODE;

/// What an element of an array takes of memory, in bytes, without its text.
pub(crate) const NODE: usize = std::mem::size_of::<ArrayNode>();

/// The most bytes of text an array has in all.
pub(crate) const MAX_ARRAY_TEXT: usize = 1024 * 1024 * 1024;

/// What an array takes of memory, in elements: each row is a vector, which
/// takes as much as three of them.
pub(crate) const fn size(rows: usize, columns: usize) -> usize {
    rows.saturating_mul(columns.saturating_add(3))
}

/// The `size` of an array that is there.
pub(crate) fn size_of(array: &[Vec<ArrayNode>]) -> usize {
    size(array.len(), array.first().map_or(0, Vec::len))
}

/// What a result takes of memory while a formula holds it, in bytes: nothing
/// to speak of but for an array.
pub(crate) fn bytes_of(result: &CalcResult) -> usize {
    let CalcResult::Array(array) = result else {
        return 0;
    };
    let text: usize = array.iter().flatten().map(text_of).sum();
    size_of(array).saturating_mul(NODE).saturating_add(text)
}

/// The bytes of text of an element.
#[inline]
pub(crate) fn text_of(element: &ArrayNode) -> usize {
    match element {
        ArrayNode::String(text) => text.len(),
        _ => 0,
    }
}

/// The error of an array that there is no memory for.
pub(crate) fn too_big(rows: usize, columns: usize) -> Option<(Error, String)> {
    (size(rows, columns) > MAX_ARRAY).then(|| {
        (
            Error::ERROR,
            format!("an array of {rows} rows and {columns} columns is too big"),
        )
    })
}

/// Checks the size of an array before it is put together from others. One no
/// larger than the largest of them, whose `size` is `from`, is as good as that.
pub(crate) fn check_size(
    rows: usize,
    columns: usize,
    from: usize,
    cell: CellReferenceIndex,
) -> Result<(), CalcResult> {
    match too_big(rows, columns) {
        Some((error, message)) if size(rows, columns) > from => {
            Err(CalcResult::new_error(error, cell, message))
        }
        _ => Ok(()),
    }
}

/// The text of an array as it is put together, element by element.
#[derive(Default)]
pub(crate) struct Building {
    text: usize,
}

impl Building {
    /// Counts an element. False when the array has more text than there is
    /// memory for: it is then an error and no array.
    #[inline]
    pub(crate) fn counts(&mut self, element: &ArrayNode) -> bool {
        self.text += text_of(element);
        self.text <= MAX_ARRAY_TEXT
    }

    /// The error of an array that was not put together.
    pub(crate) fn error(cell: CellReferenceIndex) -> CalcResult {
        CalcResult::new_error(Error::ERROR, cell, "the array is too big".to_string())
    }
}

pub fn check_array_size(rows: usize, columns: usize) -> Option<(Error, String)> {
    if columns > LAST_COLUMN as usize {
        return Some((
            Error::VALUE,
            format!("columns exceeds sheet limit of {LAST_COLUMN}"),
        ));
    }

    if rows > LAST_ROW as usize {
        return Some((
            Error::VALUE,
            format!("rows exceeds sheet limit of {LAST_ROW}"),
        ));
    }

    // If rows * columns exceeds MAX_SIZE, return #VALUE!
    // Otherwise this would be an easy way to crash the program by trying to create a huge array.
    // NB: This is a limitation of IronCalc
    if rows * columns > MAX_SIZE {
        return Some((
            Error::ERROR,
            format!("rows * columns exceeds matrix size limit of {}", MAX_SIZE),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_columns_fit_and_what_grows_past_memory_does_not() {
        let column = LAST_ROW as usize;
        let cell = CellReferenceIndex {
            sheet: 0,
            row: 1,
            column: 1,
        };
        assert!(too_big(column, MAX_COLUMNS).is_none());
        assert!(too_big(column, MAX_COLUMNS + 1).is_some());
        assert!(too_big(column, LAST_COLUMN as usize).is_some());
        assert!(too_big(usize::MAX, usize::MAX).is_some());
        // One that is as large as what it is made of is there already
        let large = MAX_COLUMNS * 2;
        assert!(check_size(column, large, size(column, large), cell).is_ok());
        assert!(check_size(column, large, size(column, large - 1), cell).is_err());
    }
}
